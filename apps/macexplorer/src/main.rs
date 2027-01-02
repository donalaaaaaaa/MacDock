#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! MacExplorer — Standalone on-demand Crystal Liquid Glass Windows 11 File Explorer.
//! Zero resident overhead when closed; shares `macdock-glass` and `macdock-ipc`.

mod context_menu;
mod fs_engine;
mod recycle_bin;
mod shell_icons;

use std::cell::{OnceCell, RefCell};
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use context_menu::{
    build_explorer_menu_items, build_recycle_bin_menu_items, compute_layout, resolve_ctx_native_explorer_target,
    resolve_ctx_properties_target, resolve_ctx_terminal_dir, ContextMenuState, CtxCmd,
};
use fs_engine::{
    breadcrumbs, classify_file, clear_system_clipboard_if_cut, clipboard_sequence_number, compress_paths_to_zip,
    create_new_folder, delete_items, enumerate_dir, enumerate_drives, enumerate_zip_entries, extract_zip_to_folder,
    filter_and_sort, format_drive_gb, format_size, has_control_chars, has_system_clipboard_files, is_already_in_dir,
    is_unc_or_device_path, is_zip_path, open_in_native_explorer, open_recycle_bin, open_terminal_here,
    open_with_shell, paste_items, paths_on_same_drive, quick_places, read_system_clipboard_files, rename_item,
    resolve_user_location, show_properties, transfer_items_to_dir, transfer_path_key, write_system_clipboard_files,
    ClipboardMode, DirWatcher, DriveInfo, FileClipboard, FsEntry, Location, QuickPlace, QuickTarget, SortKey,
};
use macdock_glass::display::Display;
use macdock_glass::gpu::{GlassSurface, PlateParams, SharedBackdrop};
use macdock_glass::text::DirectWriteCache;
use macdock_glass::virtual_list::VirtualViewport;
use macdock_glass::wallpaper;
use macdock_ipc::pipe::{pipe_path, try_send, IpcCommand, PipeServer};
use recycle_bin::{
    empty_recycle_bin, enumerate_recycle_bin, permanently_delete_entry, query_recycle_bin_summary, restore_all,
    restore_entry, RecycleEntry,
};
use shell_icons::{is_supported_thumbnail_ext, ShellIconCache};

use windows::core::{w, HRESULT, PCWSTR};
use windows::Win32::Foundation::{
    GlobalFree, HANDLE, HGLOBAL, HWND, LPARAM, LRESULT, POINT, RECT, S_FALSE, S_OK, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::{
    GetModuleHandleW, SetDefaultDllDirectories, SetDllDirectoryW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_BACK, VK_CONTROL,
    VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F2, VK_F5, VK_HOME, VK_LEFT, VK_MENU, VK_NEXT, VK_PRIOR, VK_RETURN,
    VK_RIGHT, VK_SHIFT, VK_TAB, VK_UP,
};
use windows::Win32::UI::Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetMessageW, GetWindowRect,
    IsIconic, IsZoomed, KillTimer, LoadCursorW, LoadIconW, PostMessageW, PostQuitMessage, RegisterClassW,
    SendMessageW, SetForegroundWindow, SetTimer, ShowWindow, TranslateMessage, CS_DBLCLKS, HMENU,
    HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION, HTCLIENT, HTLEFT, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT,
    ICON_BIG, ICON_SMALL, IDC_ARROW, MINMAXINFO, MSG, NCCALCSIZE_PARAMS, SC_MAXIMIZE, SC_MINIMIZE, SC_RESTORE,
    SM_CXFRAME, SM_CXPADDEDBORDER, SM_CYFRAME, SW_HIDE, SW_SHOW, WA_INACTIVE, WM_ACTIVATE, WM_APP, WM_CANCELMODE,
    WM_CAPTURECHANGED, WM_CHAR, WM_CLOSE, WM_DESTROY, WM_DPICHANGED, WM_DROPFILES, WM_EXITSIZEMOVE, WM_GETMINMAXINFO,
    WM_KEYDOWN, WM_KILLFOCUS, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONUP, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_MOVE, WM_NCCALCSIZE, WM_NCHITTEST, WM_RBUTTONUP, WM_SETICON, WM_SIZE, WM_SYSCHAR,
    WM_SYSCOMMAND, WM_SYSKEYDOWN, WM_TIMER, WNDCLASSW, WS_CLIPCHILDREN, WS_EX_NOREDIRECTIONBITMAP, WS_MAXIMIZEBOX,
    WS_MINIMIZEBOX, WS_POPUP, WS_SYSMENU, WS_THICKFRAME,
};

const WM_IPC_CMD: u32 = WM_APP + 1;
const WM_FS_CHANGED: u32 = WM_APP + 2;
const WM_ICON_HYDRATE: u32 = WM_APP + 3;
const WM_BACKDROP_READY: u32 = WM_APP + 4;
const WM_TAB_RELOAD_DONE: u32 = WM_APP + 5;
const WM_ARCHIVE_DONE: u32 = WM_APP + 6;
const WM_MOUSELEAVE: u32 = 0x02A3;
const TIMER_CONFIRM_RESET: usize = 1;
const DANGER_CONFIRM_WINDOW: Duration = Duration::from_secs(3);
/// Maximum uncached shell icons extracted synchronously during a single paint frame.
const MAX_ICON_EXTRACTIONS_PER_FRAME: usize = 8;
/// Maximum uncached WIC image thumbnails decoded synchronously during a single paint frame.
const MAX_THUMB_DECODES_PER_FRAME: usize = 6;
/// Maximum external dropped files accepted from a single `WM_DROPFILES` message.
const MAX_DROP_FILES: usize = 10_000;
/// Maximum concurrent background tab reload worker threads (prevents thread storms on rapid navigation/F5).
const MAX_CONCURRENT_RELOAD_WORKERS: usize = 4;
/// Maximum concurrent background wallpaper backdrop capture threads.
const MAX_CONCURRENT_BACKDROP_WORKERS: usize = 2;

#[derive(Clone, Copy, Default)]
struct RectF {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl RectF {
    fn contains(self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ViewDensity {
    Comfortable,
    Compact,
    Grid,
}

/// Pure, unit-testable responsive thumbnail grid layout metrics.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct GridMetrics {
    cols: usize,
    cell_w: f32,
    cell_h: f32,
    gap_x: f32,
    pad_x: f32,
    row_stride: f32,
    total_items: usize,
    total_rows: usize,
}

fn compute_grid_metrics(area_w: f32, dpi: f32, total_items: usize) -> GridMetrics {
    let dpi = dpi.max(0.5);
    let pad_x = (6.0 * dpi).round();
    let gap_x = (8.0 * dpi).round();
    let gap_y = (8.0 * dpi).round();
    let min_cell_w = (112.0 * dpi).round();
    let max_cell_w = (140.0 * dpi).round();
    let cell_h = (116.0 * dpi).round();

    let usable_w = (area_w - pad_x * 2.0).max(min_cell_w);
    let cols = (((usable_w + gap_x) / (min_cell_w + gap_x)).floor() as usize).max(1);
    let cell_w = ((usable_w - gap_x * (cols - 1) as f32) / cols as f32)
        .floor()
        .clamp(min_cell_w, max_cell_w);
    let row_stride = cell_h + gap_y;
    let total_rows = total_items.div_ceil(cols);

    GridMetrics {
        cols,
        cell_w,
        cell_h,
        gap_x,
        pad_x,
        row_stride,
        total_items,
        total_rows,
    }
}

impl GridMetrics {
    fn item_rect(self, list_x: f32, list_y: f32, scroll_y: f32, item_idx: usize) -> RectF {
        let cols = self.cols.max(1);
        let row = item_idx / cols;
        let col = item_idx % cols;
        RectF {
            x: list_x + self.pad_x + col as f32 * (self.cell_w + self.gap_x),
            y: list_y + row as f32 * self.row_stride - scroll_y,
            w: self.cell_w,
            h: self.cell_h,
        }
    }

    fn hit_test(self, local_x: f32, local_y: f32, scroll_y: f32) -> Option<usize> {
        if self.total_items == 0
            || self.cols == 0
            || !local_x.is_finite()
            || !local_y.is_finite()
            || local_y < 0.0
            || local_x < self.pad_x
        {
            return None;
        }
        let rel_x = local_x - self.pad_x;
        let stride_x = self.cell_w + self.gap_x;
        if stride_x <= 0.0 || self.row_stride <= 0.0 {
            return None;
        }
        let col = (rel_x / stride_x).floor() as usize;
        if col >= self.cols || (rel_x - col as f32 * stride_x) >= self.cell_w {
            return None;
        }
        let abs_y = local_y + scroll_y.max(0.0);
        let row = (abs_y / self.row_stride).floor() as usize;
        if (abs_y - row as f32 * self.row_stride) >= self.cell_h {
            return None;
        }
        let idx = row.checked_mul(self.cols)?.checked_add(col)?;
        (idx < self.total_items).then_some(idx)
    }
}

/// Split a filename into up to 2 display lines for compact grid tiles.
fn wrap_filename_two_lines(name: &str, max_chars_per_line: usize) -> (String, Option<String>) {
    let cap = max_chars_per_line.max(4);
    let chars: Vec<char> = name.chars().collect();
    if chars.len() <= cap {
        return (name.to_string(), None);
    }
    let line1: String = chars[..cap].iter().collect();
    let rest: String = chars[cap..].iter().collect();
    let line2 = truncate_str(&rest, cap);
    (line1, Some(line2))
}

#[derive(Clone, Debug)]
struct DragState {
    start_x: f32,
    start_y: f32,
    cur_x: f32,
    cur_y: f32,
    active: bool,
    paths: Vec<PathBuf>,
    clicked_row: usize,
    clicked_was_selected: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DropTarget {
    Row(usize, PathBuf),
    Breadcrumb(usize, PathBuf),
    SidebarPlace(usize, PathBuf),
    SidebarDrive(usize, PathBuf),
}

impl DropTarget {
    fn dir(&self) -> &Path {
        match self {
            DropTarget::Row(_, p)
            | DropTarget::Breadcrumb(_, p)
            | DropTarget::SidebarPlace(_, p)
            | DropTarget::SidebarDrive(_, p) => p.as_path(),
        }
    }
}

const CF_UNICODETEXT_FMT: u32 = 13;
const MAX_TEXT_CLIPBOARD_BYTES: usize = 64 * 1024;
const ADDRESS_BAR_MAX_CHARS: usize = 260;
const RENAME_MAX_CHARS: usize = 180;
const SEARCH_BOX_MAX_CHARS: usize = 48;

/// Combines Windows `WM_CHAR` UTF-16 code units (including high+low surrogate pairs for emoji
/// and astral-plane Unicode characters) into Rust `char` scalars without dropping or panicking.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Utf16SurrogateDecoder {
    pending_high: Option<u16>,
}

impl Utf16SurrogateDecoder {
    fn reset(&mut self) {
        self.pending_high = None;
    }

    fn decode_unit(&mut self, unit: u16) -> Option<char> {
        if (0xD800..=0xDBFF).contains(&unit) {
            self.pending_high = Some(unit);
            return None;
        }
        if (0xDC00..=0xDFFF).contains(&unit) {
            if let Some(hi) = self.pending_high.take() {
                let cp = 0x10000 + ((((hi as u32) - 0xD800) << 10) | ((unit as u32) - 0xDC00));
                return char::from_u32(cp);
            }
            return None;
        }
        self.pending_high = None;
        char::from_u32(unit as u32)
    }
}

/// Snaps `idx` down to the nearest valid UTF-8 character boundary in `0..=s.len()`.
fn floor_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Returns the previous valid UTF-8 character boundary strictly before `idx` (or `0`).
fn prev_char_boundary(s: &str, idx: usize) -> usize {
    let i = floor_char_boundary(s, idx);
    s.get(..i)
        .and_then(|prefix| prefix.char_indices().next_back().map(|(pos, _)| pos))
        .unwrap_or(0)
}

/// Returns the next valid UTF-8 character boundary strictly after `idx` (or `s.len()`).
fn next_char_boundary(s: &str, idx: usize) -> usize {
    let i = floor_char_boundary(s, idx);
    s.get(i..)
        .and_then(|suffix| suffix.chars().next().map(|ch| i + ch.len_utf8()))
        .unwrap_or(s.len())
}

/// Computes the byte index of the end of the selectable filename stem for inline rename.
/// For regular files with an extension (e.g. `报告🎉.v2.pdf`), returns the byte index of the last `.`
/// so only the stem is selected. For directories, extensionless files, dotfiles (`.gitignore`),
/// or names ending with `.` (`foo.`), selects the entire name (`name.len()`).
fn rename_stem_end_byte(name: &str, is_dir: bool) -> usize {
    if is_dir || name.is_empty() {
        return name.len();
    }
    if let Some(dot_idx) = name.rfind('.') {
        if dot_idx > 0 && dot_idx + 1 < name.len() {
            return dot_idx;
        }
    }
    name.len()
}

/// Pure-Rust, UTF-8-boundary-safe single-line text editor state for inline rename,
/// address bar, and search box inputs.
#[derive(Clone, Debug, PartialEq, Eq)]
struct TextInputState {
    buf: String,
    caret: usize,
    selection_anchor: Option<usize>,
    max_chars: usize,
}

impl TextInputState {
    fn new_at_end(buf: String, max_chars: usize) -> Self {
        let caret = buf.len();
        Self {
            buf,
            caret,
            selection_anchor: None,
            max_chars: max_chars.max(1),
        }
    }

    fn new_select_all(buf: String, max_chars: usize) -> Self {
        let len = buf.len();
        Self {
            buf,
            caret: len,
            selection_anchor: (len > 0).then_some(0),
            max_chars: max_chars.max(1),
        }
    }

    fn new_rename(name: String, is_dir: bool, max_chars: usize) -> Self {
        let stem_end = rename_stem_end_byte(&name, is_dir);
        Self {
            buf: name,
            caret: stem_end,
            selection_anchor: (stem_end > 0).then_some(0),
            max_chars: max_chars.max(1),
        }
    }

    fn clamp_boundaries(&mut self) {
        self.caret = floor_char_boundary(&self.buf, self.caret);
        if let Some(anc) = self.selection_anchor {
            let clamped = floor_char_boundary(&self.buf, anc);
            self.selection_anchor = (clamped != self.caret).then_some(clamped);
        }
    }

    fn selection_range(&self) -> Option<(usize, usize)> {
        let anc = floor_char_boundary(&self.buf, self.selection_anchor?);
        let cur = floor_char_boundary(&self.buf, self.caret);
        if anc == cur {
            None
        } else if anc < cur {
            Some((anc, cur))
        } else {
            Some((cur, anc))
        }
    }

    fn selected_text(&self) -> Option<&str> {
        let (lo, hi) = self.selection_range()?;
        self.buf.get(lo..hi)
    }

    fn copy_text(&self) -> &str {
        self.selected_text().unwrap_or(&self.buf)
    }

    fn delete_selection(&mut self) -> bool {
        self.clamp_boundaries();
        if let Some((lo, hi)) = self.selection_range() {
            self.buf.drain(lo..hi);
            self.caret = lo;
            self.selection_anchor = None;
            true
        } else {
            false
        }
    }

    fn select_all(&mut self) {
        self.caret = self.buf.len();
        self.selection_anchor = (!self.buf.is_empty()).then_some(0);
    }

    fn move_left(&mut self, extend_selection: bool) {
        self.clamp_boundaries();
        if !extend_selection {
            if let Some((lo, _)) = self.selection_range() {
                self.caret = lo;
                self.selection_anchor = None;
                return;
            }
            self.selection_anchor = None;
        } else if self.selection_anchor.is_none() {
            self.selection_anchor = Some(self.caret);
        }
        self.caret = prev_char_boundary(&self.buf, self.caret);
        self.clamp_boundaries();
    }

    fn move_right(&mut self, extend_selection: bool) {
        self.clamp_boundaries();
        if !extend_selection {
            if let Some((_, hi)) = self.selection_range() {
                self.caret = hi;
                self.selection_anchor = None;
                return;
            }
            self.selection_anchor = None;
        } else if self.selection_anchor.is_none() {
            self.selection_anchor = Some(self.caret);
        }
        self.caret = next_char_boundary(&self.buf, self.caret);
        self.clamp_boundaries();
    }

    fn move_home(&mut self, extend_selection: bool) {
        self.clamp_boundaries();
        if extend_selection {
            if self.selection_anchor.is_none() {
                self.selection_anchor = Some(self.caret);
            }
        } else {
            self.selection_anchor = None;
        }
        self.caret = 0;
        self.clamp_boundaries();
    }

    fn move_end(&mut self, extend_selection: bool) {
        self.clamp_boundaries();
        if extend_selection {
            if self.selection_anchor.is_none() {
                self.selection_anchor = Some(self.caret);
            }
        } else {
            self.selection_anchor = None;
        }
        self.caret = self.buf.len();
        self.clamp_boundaries();
    }

    fn insert_char(&mut self, ch: char) -> bool {
        if ch.is_control() {
            return false;
        }
        self.clamp_boundaries();
        let had_sel = self.delete_selection();
        if self.buf.chars().count() >= self.max_chars {
            return had_sel;
        }
        self.buf.insert(self.caret, ch);
        self.caret += ch.len_utf8();
        self.selection_anchor = None;
        true
    }

    fn insert_str(&mut self, raw: &str) -> bool {
        self.clamp_boundaries();
        let sanitized: String = raw.chars().filter(|c| !c.is_control()).collect();
        if sanitized.is_empty() {
            return false;
        }
        let had_sel = self.delete_selection();
        let remaining = self.max_chars.saturating_sub(self.buf.chars().count());
        if remaining == 0 {
            return had_sel;
        }
        let to_insert: String = sanitized.chars().take(remaining).collect();
        if to_insert.is_empty() {
            return had_sel;
        }
        self.buf.insert_str(self.caret, &to_insert);
        self.caret += to_insert.len();
        self.selection_anchor = None;
        true
    }

    fn backspace(&mut self) -> bool {
        self.clamp_boundaries();
        if self.delete_selection() {
            return true;
        }
        if self.caret == 0 {
            return false;
        }
        let prev = prev_char_boundary(&self.buf, self.caret);
        self.buf.drain(prev..self.caret);
        self.caret = prev;
        true
    }

    fn delete_forward(&mut self) -> bool {
        self.clamp_boundaries();
        if self.delete_selection() {
            return true;
        }
        if self.caret >= self.buf.len() {
            return false;
        }
        let next = next_char_boundary(&self.buf, self.caret);
        self.buf.drain(self.caret..next);
        true
    }

    fn cut_text(&mut self) -> Option<String> {
        self.clamp_boundaries();
        if let Some(sel) = self.selected_text().map(str::to_string) {
            self.delete_selection();
            Some(sel)
        } else if !self.buf.is_empty() {
            let all = std::mem::take(&mut self.buf);
            self.caret = 0;
            self.selection_anchor = None;
            Some(all)
        } else {
            None
        }
    }

    fn display_with_caret(&self, max_chars: usize) -> String {
        let cur = floor_char_boundary(&self.buf, self.caret);
        let before = self.buf.get(..cur).unwrap_or("");
        let after = self.buf.get(cur..).unwrap_or("");
        let total = self.buf.chars().count();
        if total <= max_chars {
            return format!("{before}|{after}");
        }
        let budget = max_chars.max(1);
        let before_count = before.chars().count();
        let after_count = after.chars().count();
        let take_before = before_count.min(budget.saturating_mul(2) / 3).max(budget.saturating_sub(after_count));
        let take_after = budget.saturating_sub(take_before);
        let skip_before = before_count.saturating_sub(take_before);
        let vis_before: String = before.chars().skip(skip_before).collect();
        let vis_after: String = after.chars().take(take_after).collect();
        let lead = if skip_before > 0 { "…" } else { "" };
        let trail = if after_count > take_after { "…" } else { "" };
        format!("{lead}{vis_before}|{vis_after}{trail}")
    }
}

fn read_clipboard_text(hwnd: HWND) -> Option<String> {
    unsafe {
        if OpenClipboard(hwnd).is_err() {
            return None;
        }
        let result = (|| {
            let handle = GetClipboardData(CF_UNICODETEXT_FMT).ok()?;
            let hglob = HGLOBAL(handle.0);
            let byte_size = GlobalSize(hglob);
            if !(2..=MAX_TEXT_CLIPBOARD_BYTES).contains(&byte_size) {
                return None;
            }
            let ptr = GlobalLock(hglob) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let max_u16 = byte_size / 2;
            let slice = std::slice::from_raw_parts(ptr, max_u16);
            let nul_pos = slice.iter().position(|&u| u == 0).unwrap_or(slice.len());
            let text = String::from_utf16_lossy(&slice[..nul_pos]);
            let _ = GlobalUnlock(hglob);
            Some(text)
        })();
        let _ = CloseClipboard();
        result
    }
}

fn write_clipboard_text(hwnd: HWND, text: &str) -> bool {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    wide.push(0);
    let byte_len = wide.len().saturating_mul(2);
    if byte_len == 0 || byte_len > MAX_TEXT_CLIPBOARD_BYTES {
        return false;
    }
    unsafe {
        let Ok(hglob) = GlobalAlloc(GMEM_MOVEABLE, byte_len) else {
            return false;
        };
        let ptr = GlobalLock(hglob) as *mut u16;
        if ptr.is_null() {
            let _ = GlobalFree(hglob);
            return false;
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
        let _ = GlobalUnlock(hglob);
        if OpenClipboard(hwnd).is_err() {
            let _ = GlobalFree(hglob);
            return false;
        }
        let _ = EmptyClipboard();
        let ok = SetClipboardData(CF_UNICODETEXT_FMT, HANDLE(hglob.0)).is_ok();
        let _ = CloseClipboard();
        if !ok {
            let _ = GlobalFree(hglob);
        }
        ok
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum InputFocus {
    None,
    AddressBar { input: TextInputState },
    SearchBox { input: TextInputState },
    Rename { old_path: PathBuf, input: TextInputState },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DangerConfirmKind {
    PermanentDelete,
    EmptyRecycleBin,
}

#[derive(Debug)]
struct DangerConfirmState {
    kind: DangerConfirmKind,
    armed_at: Instant,
    selection: HashSet<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HitId {
    Tab(usize),
    TabClose(usize),
    NewTab,
    WinMin,
    WinMax,
    WinClose,
    NavBack,
    NavForward,
    NavUp,
    NavRefresh,
    Breadcrumb(usize),
    AddressBarBlank,
    SearchBox,
    ClearSearch,
    ActNewFolder,
    ActRename,
    ActCopy,
    ActPaste,
    ActDelete,
    ActProperties,
    ActTerminal,
    ActToggleHidden,
    ActToggleDensity,
    ActExtractZip,
    ActOpenExternal,
    ActNativeExplorer,
    ActRestore,
    ActRestoreAll,
    ActPermanentDelete,
    ActEmptyRecycleBin,
    ActNativeRecycleBin,
    SidebarPlace(usize),
    SidebarDrive(usize),
    DriveCard(usize),
    QuickCard(usize),
    Sort(SortKey),
    CtxAction(CtxCmd),
}

struct TabReloadPayload {
    entries: Vec<FsEntry>,
    recycle_entries: Vec<RecycleEntry>,
    recycle_summary: (u64, u64),
    archive_bytes: u64,
    load_error: Option<String>,
    drives: Option<Vec<DriveInfo>>,
}

struct TabReloadResult {
    tab_id: u64,
    gen: u64,
    location: Location,
    payload: TabReloadPayload,
}

enum ArchiveOpKind {
    ExtractZip {
        origin_tab_id: u64,
        origin_loc: Location,
        navigate_into: bool,
    },
    CompressToZip {
        origin_tab_id: u64,
        dest_dir: PathBuf,
    },
}

struct ArchiveOpResult {
    gen: u64,
    kind: ArchiveOpKind,
    result: Result<PathBuf, String>,
}

fn load_location_payload(loc: &Location, refresh_drives: bool) -> TabReloadPayload {
    let drives = refresh_drives.then(enumerate_drives);
    let mut entries = Vec::new();
    let mut recycle_entries = Vec::new();
    let mut recycle_summary = (0, 0);
    let mut load_error = None;

    match loc {
        Location::ThisPc => {}
        Location::RecycleBin => {
            recycle_summary = query_recycle_bin_summary();
            match enumerate_recycle_bin() {
                Ok(list) => {
                    entries = list
                        .iter()
                        .map(|re| {
                            let ext_upper = if re.is_dir {
                                String::new()
                            } else {
                                Path::new(&re.original_name)
                                    .extension()
                                    .and_then(|s| s.to_str())
                                    .map(|s| s.to_ascii_uppercase())
                                    .unwrap_or_default()
                            };
                            let (icon_glyph, icon_accent, _) = classify_file(re.is_dir, &ext_upper);
                            FsEntry {
                                name: re.original_name.clone(),
                                path: re.r_path.clone(),
                                is_dir: re.is_dir,
                                is_hidden: false,
                                size: re.size,
                                modified_filetime: re.deleted_filetime,
                                modified_str: re.deleted_str.clone(),
                                type_label: re.original_dir.clone(),
                                icon_glyph,
                                icon_accent,
                            }
                        })
                        .collect();
                    recycle_entries = list;
                }
                Err(e) => {
                    load_error = Some(e);
                }
            }
        }
        Location::Dir(dir) => match enumerate_dir(dir) {
            Ok(list) => entries = list,
            Err(e) => load_error = Some(e),
        },
        Location::ZipArchive(zip) => match enumerate_zip_entries(zip) {
            Ok(list) => entries = list,
            Err(e) => load_error = Some(e),
        },
    }

    let archive_bytes = if matches!(loc, Location::RecycleBin | Location::ZipArchive(_)) {
        entries.iter().fold(0u64, |total, entry| total.saturating_add(entry.size))
    } else {
        0
    };

    TabReloadPayload {
        entries,
        recycle_entries,
        recycle_summary,
        archive_bytes,
        load_error,
        drives,
    }
}

struct ExplorerTab {
    id: u64,
    reload_gen: Arc<AtomicU64>,
    reload_in_flight: bool,
    reload_dirty: bool,
    reload_dirty_refresh_drives: bool,
    loading: bool,
    pending_select_name: Option<String>,
    location: Location,
    history: Vec<Location>,
    history_idx: usize,
    entries: Vec<FsEntry>,
    recycle_entries: Vec<RecycleEntry>,
    recycle_summary: (u64, u64),
    filtered: Vec<usize>,
    search: String,
    sort_key: SortKey,
    sort_desc: bool,
    scroll_y: f32,
    selected_names: HashSet<String>,
    selection_totals: OnceCell<(usize, u64)>,
    archive_bytes: u64,
    anchor_row: Option<usize>,
    cursor_row: Option<usize>,
    load_error: Option<String>,
}

impl ExplorerTab {
    fn new_unloaded(id: u64, loc: Location) -> Self {
        let is_recycle = matches!(loc, Location::RecycleBin);
        Self {
            id,
            reload_gen: Arc::new(AtomicU64::new(0)),
            reload_in_flight: false,
            reload_dirty: false,
            reload_dirty_refresh_drives: false,
            loading: false,
            pending_select_name: None,
            location: loc.clone(),
            history: vec![loc],
            history_idx: 0,
            entries: Vec::new(),
            recycle_entries: Vec::new(),
            recycle_summary: (0, 0),
            filtered: Vec::new(),
            search: String::new(),
            sort_key: if is_recycle { SortKey::Modified } else { SortKey::Name },
            sort_desc: is_recycle,
            scroll_y: 0.0,
            selected_names: HashSet::new(),
            selection_totals: OnceCell::new(),
            archive_bytes: 0,
            anchor_row: None,
            cursor_row: None,
            load_error: None,
        }
    }

    fn new_sync(id: u64, loc: Location, show_hidden: bool) -> Self {
        let mut tab = Self::new_unloaded(id, loc);
        tab.reload_sync(show_hidden);
        tab
    }

    fn invalidate_reload(&mut self) -> u64 {
        self.reload_gen.fetch_add(1, AtomicOrdering::AcqRel) + 1
    }

    fn selection_key_for(&self, entry: &FsEntry) -> String {
        if matches!(self.location, Location::RecycleBin) {
            entry.path.to_string_lossy().to_string()
        } else {
            entry.name.clone()
        }
    }

    fn is_selected(&self, entry: &FsEntry) -> bool {
        if matches!(self.location, Location::RecycleBin) {
            self.selected_names.contains(entry.path.to_string_lossy().as_ref())
        } else {
            self.selected_names.contains(&entry.name)
        }
    }

    fn selection_mut(&mut self) -> &mut HashSet<String> {
        self.selection_totals.take();
        &mut self.selected_names
    }

    fn defer_selection_for_drag(&self, row: usize, ctrl: bool, shift: bool) -> bool {
        matches!(self.location, Location::Dir(_))
            && !ctrl
            && !shift
            && self.selected_names.len() > 1
            && self
                .filtered
                .get(row)
                .and_then(|&idx| self.entries.get(idx))
                .is_some_and(|e| self.is_selected(e))
    }

    fn selection_totals(&self) -> (usize, u64) {
        *self.selection_totals.get_or_init(|| {
            if self.selected_names.is_empty() {
                return (0, 0);
            }
            let mut count = 0;
            let mut bytes = 0u64;
            for &idx in &self.filtered {
                let Some(entry) = self.entries.get(idx) else {
                    continue;
                };
                if self.is_selected(entry) {
                    count += 1;
                    if !entry.is_dir {
                        bytes = bytes.saturating_add(entry.size);
                    }
                }
            }
            (count, bytes)
        })
    }

    fn apply_payload(&mut self, payload: TabReloadPayload, show_hidden: bool) {
        self.loading = false;
        self.entries = payload.entries;
        self.recycle_entries = payload.recycle_entries;
        self.recycle_summary = payload.recycle_summary;
        self.archive_bytes = payload.archive_bytes;
        self.load_error = payload.load_error;
        if let Some(name) = self.pending_select_name.take() {
            self.selection_mut().clear();
            self.selection_mut().insert(name);
        }
        self.rebuild_filter(show_hidden);
    }

    fn reload_sync(&mut self, show_hidden: bool) {
        let payload = load_location_payload(&self.location, false);
        self.apply_payload(payload, show_hidden);
    }

    fn rebuild_filter(&mut self, show_hidden: bool) {
        let effective_hidden = show_hidden || matches!(self.location, Location::RecycleBin);
        self.filtered = filter_and_sort(
            &self.entries,
            effective_hidden,
            &self.search,
            self.sort_key,
            self.sort_desc,
        );
        // A reload can change sizes even when all the selected names survive.
        self.selection_totals.take();
        if !self.selected_names.is_empty() {
            self.selected_names = self
                .filtered
                .iter()
                .filter_map(|&idx| self.entries.get(idx))
                .filter(|entry| self.is_selected(entry))
                .map(|entry| self.selection_key_for(entry))
                .collect();
        }
        if let Some(cur) = self.cursor_row {
            if self.filtered.is_empty() {
                self.cursor_row = None;
            } else if cur >= self.filtered.len() {
                self.cursor_row = Some(self.filtered.len() - 1);
            }
        }
        if let Some(anc) = self.anchor_row {
            if self.filtered.is_empty() {
                self.anchor_row = None;
            } else if anc >= self.filtered.len() {
                self.anchor_row = Some(self.filtered.len() - 1);
            }
        }
        if self.filtered.is_empty() {
            self.scroll_y = 0.0;
        }
    }

    fn prepare_navigate(&mut self, loc: Location, push_history: bool) {
        let was_recycle = matches!(self.location, Location::RecycleBin);
        let next_recycle = matches!(loc, Location::RecycleBin);
        if push_history && self.location != loc {
            self.history.truncate(self.history_idx + 1);
            self.history.push(loc.clone());
            self.history_idx = self.history.len() - 1;
        }
        self.location = loc;
        if next_recycle && !was_recycle {
            self.sort_key = SortKey::Modified;
            self.sort_desc = true;
        } else if was_recycle && !next_recycle {
            self.sort_key = SortKey::Name;
            self.sort_desc = false;
        }
        self.search.clear();
        self.scroll_y = 0.0;
        self.reload_in_flight = false;
        self.reload_dirty = false;
        self.reload_dirty_refresh_drives = false;
        self.pending_select_name = None;
        self.selection_mut().clear();
        self.anchor_row = None;
        self.cursor_row = None;
        self.load_error = None;
    }

    fn can_back(&self) -> bool {
        self.history_idx > 0
    }

    fn can_forward(&self) -> bool {
        self.history_idx + 1 < self.history.len()
    }

    fn prepare_go_back(&mut self) -> bool {
        if self.can_back() {
            self.history_idx -= 1;
            let target = self.history[self.history_idx].clone();
            self.prepare_navigate(target, false);
            true
        } else {
            false
        }
    }

    fn prepare_go_forward(&mut self) -> bool {
        if self.can_forward() {
            self.history_idx += 1;
            let target = self.history[self.history_idx].clone();
            self.prepare_navigate(target, false);
            true
        } else {
            false
        }
    }

    fn selected_entries(&self) -> Vec<&FsEntry> {
        self.filtered
            .iter()
            .filter_map(|&idx| self.entries.get(idx))
            .filter(|entry| self.is_selected(entry))
            .collect()
    }

    fn selected_recycle_entries(&self) -> Vec<RecycleEntry> {
        if !matches!(self.location, Location::RecycleBin) {
            return Vec::new();
        }
        self.filtered
            .iter()
            .filter_map(|&idx| {
                let entry = self.entries.get(idx)?;
                if self.is_selected(entry) {
                    self.recycle_entries.get(idx).cloned()
                } else {
                    None
                }
            })
            .collect()
    }
}

/// Deferred window visibility transition applied outside `APP.borrow_mut()` so synchronous
/// Win32 messages (`WM_SHOWWINDOW`, `WM_ACTIVATE`, `WM_SIZE`) never re-enter while borrowed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingVisibility {
    Hide,
    ShowForeground,
}

/// Modal Windows shell operations deferred until after `APP.borrow_mut()` is released so nested
/// Win32 modal message loops cannot drop messages or cause `RefCell` re-entrancy panics.
enum PendingShellOp {
    Paste {
        clip: FileClipboard,
        dest: PathBuf,
        before_seq: u32,
        used_system: bool,
    },
    Delete {
        paths: Vec<PathBuf>,
        permanent: bool,
        from_drop_to_recycle: bool,
    },
    Transfer {
        paths: Vec<PathBuf>,
        dest: PathBuf,
        is_move: bool,
        show_dest_name: bool,
    },
    EmptyRecycleBin,
    Properties {
        path: PathBuf,
    },
}

type PendingBackdrop = Arc<Mutex<Option<(u64, isize, f32, wallpaper::WallpaperStrip)>>>;

struct ExplorerApp {
    hwnd: HWND,
    surface: GlassSurface,
    backdrop: Option<SharedBackdrop>,
    backdrop_mon: isize,
    backdrop_dpi: f32,
    dark_mode: bool,
    dpi: f32,
    width: u32,
    height: u32,
    smoke_only: bool,
    standby: bool,
    pending_visibility: Option<PendingVisibility>,
    pending_shell_op: Option<PendingShellOp>,
    modal_op_in_flight: bool,

    text: DirectWriteCache,
    shell_icons: ShellIconCache,
    show_hidden: bool,
    density: ViewDensity,
    places: Vec<QuickPlace>,
    drives: Vec<DriveInfo>,
    tabs: Vec<ExplorerTab>,
    active_tab: usize,
    clipboard: Option<FileClipboard>,
    clipboard_seq: Option<u32>,
    focus: InputFocus,
    utf16_decoder: Utf16SurrogateDecoder,
    watcher: Option<DirWatcher>,
    pending_icon_hydrate: bool,

    viewport: VirtualViewport,
    grid_metrics: GridMetrics,
    list_rect: RectF,
    scrollbar_track: RectF,
    scrollbar_thumb: Option<RectF>,
    dragging_scrollbar: Option<(f32, f32)>,
    drag_state: Option<DragState>,
    drag_drop_target: Option<DropTarget>,

    hover_hit: Option<HitId>,
    hover_row: Option<usize>,
    tracking_mouse: bool,
    hit_spots: Vec<(HitId, RectF)>,
    current_crumbs: Vec<(String, Location)>,
    ctx_menu: Option<ContextMenuState>,
    ctx_target_entry: Option<FsEntry>,
    danger_confirm: Option<DangerConfirmState>,
    status_msg: Option<(String, Instant)>,

    ipc_queue: Arc<Mutex<VecDeque<IpcCommand>>>,
    _ipc_server: Option<PipeServer>,
    window_alive: Arc<AtomicBool>,
    backdrop_gen: Arc<AtomicU64>,
    backdrop_workers: WorkerSlotPool,
    backdrop_dirty: bool,
    pending_backdrop: PendingBackdrop,
    next_tab_id: u64,
    reload_workers: WorkerSlotPool,
    pending_reloads: Arc<Mutex<VecDeque<TabReloadResult>>>,
    archive_gen: Arc<AtomicU64>,
    archive_in_flight: Arc<AtomicBool>,
    pending_archive_ops: Arc<Mutex<VecDeque<ArchiveOpResult>>>,
}

impl Drop for ExplorerApp {
    fn drop(&mut self) {
        self.window_alive.store(false, AtomicOrdering::Release);
        self.backdrop_gen.fetch_add(1, AtomicOrdering::AcqRel);
        self.backdrop_dirty = false;
        self.archive_gen.fetch_add(1, AtomicOrdering::AcqRel);
        self.watcher = None;
        for tab in &mut self.tabs {
            tab.invalidate_reload();
            tab.reload_dirty = false;
            tab.reload_dirty_refresh_drives = false;
        }
        *lock_recover(&self.pending_backdrop) = None;
        lock_recover(&self.pending_reloads).clear();
        lock_recover(&self.pending_archive_ops).clear();
    }
}

thread_local! {
    static APP: RefCell<Option<ExplorerApp>> = const { RefCell::new(None) };
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}…")
    } else {
        collected
    }
}

fn key_down(vk: u16) -> bool {
    unsafe { (GetKeyState(vk as i32) as u16 & 0x8000) != 0 }
}

fn is_repeated_delete(vk: u16, key_data: isize) -> bool {
    // WM_KEYDOWN bit 30 distinguishes auto-repeat from a fresh key press.
    vk == VK_DELETE.0 && key_data & (1 << 30) != 0
}

/// Returns `true` if a `WM_SYSCHAR` character corresponds to an Alt+letter shortcut handled
/// directly by MacExplorer (e.g. `Alt+D` address bar focus) and should return `LRESULT(0)`
/// to suppress the default Win32 menu beep without blocking `Alt+Space` system menu.
fn is_handled_syschar(wp: usize) -> bool {
    char::from_u32(wp as u32).is_some_and(|ch| ch.eq_ignore_ascii_case(&'d'))
}

unsafe fn apply_window_visibility(hwnd: HWND, vis: PendingVisibility) {
    match vis {
        PendingVisibility::Hide => {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        PendingVisibility::ShowForeground => {
            if IsIconic(hwnd).as_bool() {
                let _ = PostMessageW(hwnd, WM_SYSCOMMAND, WPARAM(SC_RESTORE as usize), LPARAM(0));
            } else {
                let _ = ShowWindow(hwnd, SW_SHOW);
            }
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

fn should_accept_backdrop(
    standby: bool,
    ready_gen: u64,
    current_gen: u64,
    ready_mon: isize,
    current_mon: isize,
    ready_dpi: f32,
    current_dpi: f32,
) -> bool {
    !standby
        && ready_gen == current_gen
        && ready_mon == current_mon
        && (ready_dpi - current_dpi).abs() < 0.01
}

/// Gate background directory/archive/recycle-bin reload results by standby state, generation token,
/// and target location so stale worker completions never overwrite a newer navigation or tab state.
fn should_accept_tab_reload(
    standby: bool,
    ready_gen: u64,
    current_gen: u64,
    ready_loc: &Location,
    current_loc: &Location,
) -> bool {
    !standby && ready_gen == current_gen && ready_loc == current_loc
}

/// Gate background ZIP extract/compress completions by standby state and generation token.
fn should_accept_archive_op(standby: bool, ready_gen: u64, current_gen: u64) -> bool {
    !standby && ready_gen == current_gen
}

/// Returns `true` iff `CoInitializeEx` incremented this thread's COM initialization count
/// (`S_OK` or `S_FALSE`) and therefore requires a matching `CoUninitialize()` call.
/// Never returns `true` for `RPC_E_CHANGED_MODE` or any other failure `HRESULT`.
fn should_uninitialize_com(hr: HRESULT) -> bool {
    hr == S_OK || hr == S_FALSE
}

/// RAII guard for Win32 STA COM apartment initialization.
/// Calls `CoUninitialize()` on drop ONLY when `CoInitializeEx` returned `S_OK` or `S_FALSE`.
struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn init_sta() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        Self {
            should_uninit: should_uninitialize_com(hr),
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

/// Take and drop the thread-local `ExplorerApp` outside the `RefCell` borrow so reentrant
/// teardown cannot panic and all COM/D3D11/DirectWrite/WIC resources release before `CoUninitialize()`.
fn clear_thread_local_app() {
    let app = APP.with(|cell| cell.borrow_mut().take());
    drop(app);
}

/// RAII guard that guarantees thread-local `APP` is cleared and the shared D3D11/DXGI/DirectComposition
/// core is released strictly before `ComGuard` calls `CoUninitialize()`.
struct AppTlsCleanupGuard;

impl Drop for AppTlsCleanupGuard {
    fn drop(&mut self) {
        clear_thread_local_app();
        macdock_glass::gpu::release_shared_gpu();
    }
}

/// Acquire a `Mutex` lock, recovering the inner value if a previous holder panicked instead of
/// panicking or silently dropping updates.
fn lock_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Bounded concurrency gate for background worker threads to defend against thread storms.
#[derive(Clone)]
struct WorkerSlotPool {
    active: Arc<AtomicUsize>,
    max_concurrent: usize,
}

struct WorkerSlotGuard {
    active: Arc<AtomicUsize>,
}

impl WorkerSlotPool {
    fn new(max_concurrent: usize) -> Self {
        Self {
            active: Arc::new(AtomicUsize::new(0)),
            max_concurrent: max_concurrent.max(1),
        }
    }

    fn try_acquire(&self) -> Option<WorkerSlotGuard> {
        let mut cur = self.active.load(AtomicOrdering::Acquire);
        while cur < self.max_concurrent {
            match self.active.compare_exchange_weak(
                cur,
                cur + 1,
                AtomicOrdering::AcqRel,
                AtomicOrdering::Acquire,
            ) {
                Ok(_) => {
                    return Some(WorkerSlotGuard {
                        active: self.active.clone(),
                    });
                }
                Err(next) => cur = next,
            }
        }
        None
    }

    fn active_count(&self) -> usize {
        self.active.load(AtomicOrdering::Acquire)
    }

    fn max_concurrent(&self) -> usize {
        self.max_concurrent
    }
}

impl Drop for WorkerSlotGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, AtomicOrdering::AcqRel);
    }
}

/// RAII guard that resets an `AtomicBool` flag to `false` when a background worker exits or panics.
struct AtomicFlagReset(Arc<AtomicBool>);

impl Drop for AtomicFlagReset {
    fn drop(&mut self) {
        self.0.store(false, AtomicOrdering::Release);
    }
}

/// Returns `true` only when no modal Win32 shell operation, queued shell operation, or background
/// archive worker is active, so `enter_standby()` never hides a parented modal dialog or drops an
/// active ZIP operation's completion status.
fn can_enter_standby(
    modal_op_in_flight: bool,
    has_pending_shell_op: bool,
    archive_op_in_flight: bool,
) -> bool {
    !modal_op_in_flight && !has_pending_shell_op && !archive_op_in_flight
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FsChangeReloadAction {
    Ignore,
    DeferDirty,
    StartNow,
}

/// Coalesce `DirWatcher` burst notifications against an in-flight tab reload so bursts do not
/// cancel in-flight workers (starvation) or spawn unbounded reload threads.
fn decide_fs_change_reload(is_dir_location: bool, reload_in_flight: bool) -> FsChangeReloadAction {
    if !is_dir_location {
        FsChangeReloadAction::Ignore
    } else if reload_in_flight {
        FsChangeReloadAction::DeferDirty
    } else {
        FsChangeReloadAction::StartNow
    }
}

/// Clear `hover_row` if an async reload or search filter shrunk `filtered` past it.
fn clamp_hover_row(hover_row: Option<usize>, filtered_len: usize) -> Option<usize> {
    hover_row.filter(|&r| r < filtered_len)
}

/// Returns `true` if an active inline rename targets a path that no longer exists in `entries`
/// after an async reload completed.
fn should_cancel_rename_after_reload(rename_old_path: &Path, entries: &[FsEntry]) -> bool {
    let target_key = transfer_path_key(rename_old_path);
    !entries.iter().any(|e| transfer_path_key(&e.path) == target_key)
}

fn is_valid_drop_dir_paths(
    target_dir: &Path,
    current_dir: Option<&Path>,
    dragged_paths: &[PathBuf],
    allow_current_dir: bool,
) -> bool {
    if is_unc_or_device_path(target_dir) || has_control_chars(target_dir) {
        return false;
    }
    let target_key = transfer_path_key(target_dir);
    if target_key.as_os_str().is_empty() {
        return false;
    }
    if !allow_current_dir {
        if let Some(cur) = current_dir {
            if transfer_path_key(cur) == target_key {
                return false;
            }
        }
    }
    for p in dragged_paths {
        let p_key = transfer_path_key(p);
        if target_key.starts_with(&p_key) {
            return false;
        }
    }
    true
}

impl ExplorerApp {
    fn new(hwnd: HWND, initial_loc: Location, smoke_only: bool, start_standby: bool) -> windows::core::Result<Self> {
        // Load places, drives, and initial tab in parallel with D3D11 + DComp startup.
        // Uses fallible Builder::spawn so thread creation failure falls back cleanly instead of aborting.
        let fallback_loc = initial_loc.clone();
        let init_worker = std::thread::Builder::new()
            .name("macexplorer-init".into())
            .spawn(move || {
                let _com = ComGuard::init_sta();
                let places = quick_places();
                let drives = enumerate_drives();
                let first_tab = ExplorerTab::new_sync(1, initial_loc, false);
                (places, drives, first_tab)
            })
            .ok();

        let disp = Display::from_hwnd(hwnd);
        let dpi = disp.scale;
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rc);
        }
        let w = (rc.right - rc.left).max(1) as u32;
        let h = (rc.bottom - rc.top).max(1) as u32;

        let mut surface = GlassSurface::attach_hwnd(hwnd)?;
        surface.resize(w, h)?;

        let window_alive = Arc::new(AtomicBool::new(true));
        let backdrop_gen = Arc::new(AtomicU64::new(0));
        let ipc_queue = Arc::new(Mutex::new(VecDeque::new()));
        let ipc_server = if smoke_only {
            None
        } else {
            let raw_hwnd = hwnd.0 as isize;
            let q = ipc_queue.clone();
            let alive = window_alive.clone();
            Some(PipeServer::start(pipe_path("MacExplorer"), move |cmd| {
                if !alive.load(AtomicOrdering::Acquire) {
                    return;
                }
                lock_recover(&q).push_back(cmd);
                if alive.load(AtomicOrdering::Acquire) {
                    unsafe {
                        let _ = PostMessageW(HWND(raw_hwnd as *mut _), WM_IPC_CMD, WPARAM(0), LPARAM(0));
                    }
                }
            }))
        };

        let (places, drives, first_tab) = init_worker
            .and_then(|handle| handle.join().ok())
            .unwrap_or_else(|| {
                (
                    quick_places(),
                    enumerate_drives(),
                    ExplorerTab::new_sync(1, fallback_loc, false),
                )
            });

        let mut app = Self {
            hwnd,
            surface,
            backdrop: None,
            backdrop_mon: 0,
            backdrop_dpi: 0.0,
            dark_mode: true,
            dpi,
            width: w,
            height: h,
            smoke_only,
            standby: start_standby,
            pending_visibility: None,
            pending_shell_op: None,
            modal_op_in_flight: false,
            text: DirectWriteCache::with_capacity(512),
            shell_icons: ShellIconCache::new(),
            show_hidden: false,
            density: ViewDensity::Comfortable,
            places,
            drives,
            tabs: vec![first_tab],
            active_tab: 0,
            clipboard: None,
            clipboard_seq: None,
            focus: InputFocus::None,
            utf16_decoder: Utf16SurrogateDecoder::default(),
            watcher: None,
            pending_icon_hydrate: false,
            viewport: VirtualViewport::new(0, 32.0 * dpi, 420.0),
            grid_metrics: GridMetrics::default(),
            list_rect: RectF::default(),
            scrollbar_track: RectF::default(),
            scrollbar_thumb: None,
            dragging_scrollbar: None,
            drag_state: None,
            drag_drop_target: None,
            hover_hit: None,
            hover_row: None,
            tracking_mouse: false,
            hit_spots: Vec::new(),
            current_crumbs: Vec::new(),
            ctx_menu: None,
            ctx_target_entry: None,
            danger_confirm: None,
            status_msg: None,
            ipc_queue,
            _ipc_server: ipc_server,
            window_alive,
            backdrop_gen,
            backdrop_workers: WorkerSlotPool::new(MAX_CONCURRENT_BACKDROP_WORKERS),
            backdrop_dirty: false,
            pending_backdrop: Arc::new(Mutex::new(None)),
            next_tab_id: 2,
            reload_workers: WorkerSlotPool::new(MAX_CONCURRENT_RELOAD_WORKERS),
            pending_reloads: Arc::new(Mutex::new(VecDeque::new())),
            archive_gen: Arc::new(AtomicU64::new(0)),
            archive_in_flight: Arc::new(AtomicBool::new(false)),
            pending_archive_ops: Arc::new(Mutex::new(VecDeque::new())),
        };
        if !start_standby {
            app.ensure_backdrop(true);
            app.sync_watcher();
        }
        Ok(app)
    }

    /// Clean wallpaper-backed live refraction: loads a cached 1/4-res frosted monitor wallpaper in <1ms
    /// (or computes it asynchronously on a worker thread on first cache miss so frame 1 paints instantly).
    fn ensure_backdrop(&mut self, force: bool) {
        if self.standby {
            return;
        }
        let mut wr = RECT::default();
        if unsafe { GetWindowRect(self.hwnd, &mut wr) }.is_err() {
            return;
        }
        self.surface.set_origin(wr.left, wr.top);
        let disp = Display::from_hwnd(self.hwnd);
        let mon_id = disp.id.0 as isize;
        if !force
            && self.backdrop.is_some()
            && self.backdrop_mon == mon_id
            && (self.backdrop_dpi - disp.scale).abs() < 0.01
        {
            return;
        }
        self.dpi = disp.scale;
        self.backdrop_mon = mon_id;
        self.backdrop_dpi = disp.scale;

        let blur_r = (9.0 * self.dpi).round().max(6.0) as usize;
        if let Some(strip) = wallpaper::try_load_cached_frosted_monitor(disp.rect, blur_r, 0.0) {
            self.backdrop_gen.fetch_add(1, AtomicOrdering::AcqRel);
            self.backdrop_dirty = false;
            *lock_recover(&self.pending_backdrop) = None;
            self.dark_mode = strip.is_dark();
            self.backdrop = SharedBackdrop::upload(&strip).ok();
            return;
        }
        if self.smoke_only {
            self.backdrop_dirty = false;
            let strip = wallpaper::capture_frosted_monitor(disp.rect, blur_r, 0.0);
            self.dark_mode = strip.is_dark();
            self.backdrop = SharedBackdrop::upload(&strip).ok();
            return;
        }
        let my_gen = self.backdrop_gen.fetch_add(1, AtomicOrdering::AcqRel) + 1;
        let Some(slot_guard) = self.backdrop_workers.try_acquire() else {
            self.backdrop_dirty = true;
            return;
        };
        self.backdrop_dirty = false;
        let rect = disp.rect;
        let dpi = self.dpi;
        let slot = self.pending_backdrop.clone();
        let gen_arc = self.backdrop_gen.clone();
        let alive = self.window_alive.clone();
        let raw_hwnd = self.hwnd.0 as isize;
        let _ = std::thread::Builder::new()
            .name("macexplorer-backdrop".into())
            .spawn(move || {
                let strip = {
                    let _com = ComGuard::init_sta();
                    wallpaper::capture_frosted_monitor(rect, blur_r, 0.0)
                };
                if gen_arc.load(AtomicOrdering::Acquire) == my_gen && alive.load(AtomicOrdering::Acquire) {
                    let mut guard = lock_recover(&slot);
                    if gen_arc.load(AtomicOrdering::Acquire) == my_gen {
                        *guard = Some((my_gen, mon_id, dpi, strip));
                    }
                }
                // Release slot before posting WM_BACKDROP_READY so any deferred capture can start immediately.
                drop(slot_guard);
                if alive.load(AtomicOrdering::Acquire) {
                    unsafe {
                        let _ = PostMessageW(HWND(raw_hwnd as *mut _), WM_BACKDROP_READY, WPARAM(0), LPARAM(0));
                    }
                }
            });
    }

    fn apply_ready_backdrop(&mut self) {
        let ready = lock_recover(&self.pending_backdrop).take();
        if let Some((ready_gen, mon_id, dpi, strip)) = ready {
            if should_accept_backdrop(
                self.standby,
                ready_gen,
                self.backdrop_gen.load(AtomicOrdering::Acquire),
                mon_id,
                self.backdrop_mon,
                dpi,
                self.backdrop_dpi,
            ) {
                self.dark_mode = strip.is_dark();
                self.backdrop = SharedBackdrop::upload(&strip).ok();
            }
        }
        if self.backdrop_dirty && !self.standby {
            self.backdrop_dirty = false;
            self.ensure_backdrop(true);
        }
    }

    fn sync_watcher(&mut self) {
        if self.smoke_only {
            self.watcher = None;
            return;
        }
        let target_dir = match &self.tabs[self.active_tab].location {
            Location::Dir(d) => Some(d.clone()),
            _ => None,
        };
        if let Some(ref existing) = self.watcher {
            if target_dir.as_deref() == Some(existing.watched_dir.as_path()) {
                return;
            }
        }
        self.watcher = target_dir.and_then(|d| DirWatcher::start(d, self.hwnd, WM_FS_CHANGED));
    }

    fn tab(&self) -> &ExplorerTab {
        &self.tabs[self.active_tab]
    }

    fn tab_mut(&mut self) -> &mut ExplorerTab {
        &mut self.tabs[self.active_tab]
    }

    fn set_status(&mut self, msg: impl Into<String>) {
        self.status_msg = Some((msg.into(), Instant::now()));
    }

    fn dismiss_ctx_menu(&mut self) {
        self.ctx_menu = None;
        self.ctx_target_entry = None;
    }

    fn is_confirm_armed(&self, kind: DangerConfirmKind) -> bool {
        self.danger_confirm.as_ref().is_some_and(|c| {
            c.kind == kind
                && c.armed_at.elapsed() < DANGER_CONFIRM_WINDOW
                && c.selection == self.tab().selected_names
        })
    }

    fn disarm_confirm(&mut self) {
        if self.danger_confirm.take().is_none() {
            return;
        }
        self.status_msg = None;
        if !self.smoke_only {
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_CONFIRM_RESET);
            }
        }
    }

    fn arm_confirm(&mut self, kind: DangerConfirmKind) {
        self.danger_confirm = Some(DangerConfirmState {
            kind,
            armed_at: Instant::now(),
            selection: self.tab().selected_names.clone(),
        });
        if !self.smoke_only {
            unsafe {
                let _ = SetTimer(self.hwnd, TIMER_CONFIRM_RESET, 3050, None);
            }
        }
        match kind {
            DangerConfirmKind::PermanentDelete => {
                self.set_status("请再次点击「永久删除」或按 Delete 确认（3秒内）");
            }
            DangerConfirmKind::EmptyRecycleBin => {
                self.set_status("请再次点击「清空回收站」确认（3秒内）");
            }
        }
    }

    fn location_changed(&mut self) {
        self.cancel_drag();
        self.focus = InputFocus::None;
        self.dismiss_ctx_menu();
        self.disarm_confirm();
        self.sync_watcher();
    }

    fn alloc_tab_id(&mut self) -> u64 {
        let id = self.next_tab_id;
        self.next_tab_id = self.next_tab_id.wrapping_add(1).max(1);
        id
    }

    fn sanitize_active_tab_ui_state(&mut self) {
        let filtered_len = self.tab().filtered.len();
        self.hover_row = clamp_hover_row(self.hover_row, filtered_len);
        if !self.tab().loading {
            if let InputFocus::Rename { ref old_path, .. } = self.focus {
                if should_cancel_rename_after_reload(old_path, &self.tab().entries) {
                    self.focus = InputFocus::None;
                }
            }
        }
    }

    /// Start loading `self.tabs[tab_idx]` off the UI thread with generation-ID cancellation.
    /// In `smoke_only` mode (no Win32 message loop), executes synchronously.
    fn start_tab_reload(&mut self, tab_idx: usize, clear_existing: bool, refresh_drives: bool) {
        let Some(tab) = self.tabs.get_mut(tab_idx) else { return };
        let my_gen = tab.invalidate_reload();
        tab.reload_dirty = false;
        tab.reload_dirty_refresh_drives = false;
        let loc = tab.location.clone();
        let tab_id = tab.id;

        if clear_existing {
            tab.entries.clear();
            tab.recycle_entries.clear();
            tab.recycle_summary = (0, 0);
            tab.filtered.clear();
            tab.archive_bytes = 0;
            tab.load_error = None;
            if tab_idx == self.active_tab {
                self.hover_row = None;
            }
        }

        if self.smoke_only || (matches!(loc, Location::ThisPc) && !refresh_drives) {
            let payload = load_location_payload(&loc, refresh_drives);
            if let Some(drives) = payload.drives.as_ref() {
                self.drives = drives.clone();
            }
            let show_hidden = self.show_hidden;
            if let Some(tab) = self.tabs.get_mut(tab_idx) {
                tab.reload_in_flight = false;
                tab.apply_payload(payload, show_hidden);
            }
            if tab_idx == self.active_tab {
                self.sanitize_active_tab_ui_state();
            }
            return;
        }

        let Some(slot_guard) = self.reload_workers.try_acquire() else {
            if let Some(tab) = self.tabs.get_mut(tab_idx) {
                tab.reload_in_flight = false;
                tab.reload_dirty = true;
                tab.reload_dirty_refresh_drives |= refresh_drives;
                if clear_existing {
                    tab.loading = true;
                }
            }
            return;
        };

        let gen_arc = {
            let Some(tab) = self.tabs.get_mut(tab_idx) else { return };
            tab.reload_in_flight = true;
            if clear_existing {
                tab.loading = true;
            }
            tab.reload_gen.clone()
        };
        let alive = self.window_alive.clone();
        let queue = self.pending_reloads.clone();
        let raw_hwnd = self.hwnd.0 as isize;

        if std::thread::Builder::new()
            .name("macexplorer-reload".into())
            .spawn(move || {
                if gen_arc.load(AtomicOrdering::Acquire) == my_gen && alive.load(AtomicOrdering::Acquire) {
                    let payload = {
                        let _com = ComGuard::init_sta();
                        load_location_payload(&loc, refresh_drives)
                    };
                    if gen_arc.load(AtomicOrdering::Acquire) == my_gen && alive.load(AtomicOrdering::Acquire) {
                        let mut q = lock_recover(&queue);
                        if gen_arc.load(AtomicOrdering::Acquire) == my_gen {
                            q.push_back(TabReloadResult {
                                tab_id,
                                gen: my_gen,
                                location: loc,
                                payload,
                            });
                        }
                    }
                }
                // Release worker slot before posting WM_TAB_RELOAD_DONE so deferred reloads can start immediately.
                drop(slot_guard);
                if alive.load(AtomicOrdering::Acquire) {
                    unsafe {
                        let _ = PostMessageW(HWND(raw_hwnd as *mut _), WM_TAB_RELOAD_DONE, WPARAM(0), LPARAM(0));
                    }
                }
            })
            .is_err()
        {
            if let Some(tab) = self.tabs.get_mut(tab_idx) {
                tab.reload_in_flight = false;
                tab.loading = false;
            }
        }
    }

    fn apply_ready_reloads(&mut self) -> bool {
        let ready: Vec<TabReloadResult> = lock_recover(&self.pending_reloads).drain(..).collect();
        let mut applied_active = false;
        let show_hidden = self.show_hidden;
        for item in ready {
            let Some(tab_idx) = self.tabs.iter().position(|t| t.id == item.tab_id) else {
                continue;
            };
            let current_gen = self.tabs[tab_idx].reload_gen.load(AtomicOrdering::Acquire);
            if !should_accept_tab_reload(
                self.standby,
                item.gen,
                current_gen,
                &item.location,
                &self.tabs[tab_idx].location,
            ) {
                continue;
            }
            let mut payload = item.payload;
            if let Some(drives) = payload.drives.take() {
                self.drives = drives;
            }
            self.tabs[tab_idx].reload_in_flight = false;
            self.tabs[tab_idx].apply_payload(payload, show_hidden);
            if tab_idx == self.active_tab {
                applied_active = true;
                self.sanitize_active_tab_ui_state();
            }
        }
        if !self.standby {
            // Prioritize the active tab first, then background tabs, when draining deferred reloads.
            let mut dirty_order: Vec<usize> = Vec::new();
            if self
                .tabs
                .get(self.active_tab)
                .is_some_and(|t| t.reload_dirty && !t.reload_in_flight)
            {
                dirty_order.push(self.active_tab);
            }
            for (idx, tab) in self.tabs.iter().enumerate() {
                if idx != self.active_tab && tab.reload_dirty && !tab.reload_in_flight {
                    dirty_order.push(idx);
                }
            }
            for tab_idx in dirty_order {
                if self.reload_workers.active_count() >= self.reload_workers.max_concurrent() {
                    break;
                }
                if let Some(tab) = self.tabs.get_mut(tab_idx) {
                    if tab.reload_dirty && !tab.reload_in_flight {
                        let refresh_drives =
                            tab.reload_dirty_refresh_drives || matches!(tab.location, Location::ThisPc);
                        tab.reload_dirty = false;
                        tab.reload_dirty_refresh_drives = false;
                        self.start_tab_reload(tab_idx, false, refresh_drives);
                    }
                }
            }
        }
        applied_active
    }

    fn apply_ready_archive_ops(&mut self) -> bool {
        let ready: Vec<ArchiveOpResult> = lock_recover(&self.pending_archive_ops).drain(..).collect();
        if ready.is_empty() {
            return false;
        }
        let current_gen = self.archive_gen.load(AtomicOrdering::Acquire);
        let mut changed = false;
        for item in ready {
            if !should_accept_archive_op(self.standby, item.gen, current_gen) {
                continue;
            }
            changed = true;
            match (item.kind, item.result) {
                (
                    ArchiveOpKind::ExtractZip {
                        origin_tab_id,
                        origin_loc,
                        navigate_into,
                    },
                    Ok(dest_dir),
                ) => {
                    let folder_name = dest_dir
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("解压文件")
                        .to_string();
                    let still_on_origin = self.tab().id == origin_tab_id && self.tab().location == origin_loc;
                    if navigate_into && still_on_origin {
                        self.navigate_current(Location::Dir(dest_dir));
                        self.set_status(format!("已解压并打开「{folder_name}」"));
                    } else {
                        if let Some(parent) = dest_dir.parent() {
                            if matches!(&self.tab().location, Location::Dir(cur) if cur == parent) {
                                self.tab_mut().pending_select_name = Some(folder_name.clone());
                                self.refresh_current_on_fs_change();
                            }
                        }
                        self.set_status(format!("已解压至「{folder_name}」"));
                    }
                }
                (
                    ArchiveOpKind::CompressToZip {
                        origin_tab_id,
                        dest_dir,
                    },
                    Ok(archive_path),
                ) => {
                    let archive_name = archive_path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("归档.zip")
                        .to_string();
                    if self.tab().id == origin_tab_id
                        && matches!(&self.tab().location, Location::Dir(cur) if cur == &dest_dir)
                    {
                        self.tab_mut().pending_select_name = Some(archive_name.clone());
                        self.refresh_current_on_fs_change();
                    }
                    self.set_status(format!("已创建压缩包「{archive_name}」"));
                }
                (_, Err(e)) => {
                    self.set_status(e);
                }
            }
        }
        changed
    }

    fn open_new_tab(&mut self, loc: Location) {
        let id = self.alloc_tab_id();
        let refresh_drives = matches!(loc, Location::ThisPc);
        self.tabs.push(ExplorerTab::new_unloaded(id, loc));
        self.active_tab = self.tabs.len() - 1;
        self.start_tab_reload(self.active_tab, true, refresh_drives);
        self.location_changed();
    }

    fn enter_standby(&mut self) {
        let archive_busy = self.archive_in_flight.load(AtomicOrdering::Acquire);
        if !can_enter_standby(self.modal_op_in_flight, self.pending_shell_op.is_some(), archive_busy) {
            self.set_status(if archive_busy {
                "请等待当前压缩/解压操作完成"
            } else {
                "请等待当前文件操作完成"
            });
            self.render();
            return;
        }
        self.standby = true;
        self.backdrop_gen.fetch_add(1, AtomicOrdering::AcqRel);
        self.backdrop_dirty = false;
        self.archive_gen.fetch_add(1, AtomicOrdering::AcqRel);
        for tab in &mut self.tabs {
            tab.invalidate_reload();
            tab.reload_dirty = false;
            tab.reload_dirty_refresh_drives = false;
        }
        *lock_recover(&self.pending_backdrop) = None;
        {
            let mut q = lock_recover(&self.pending_reloads);
            q.clear();
            q.shrink_to_fit();
        }
        {
            let mut q = lock_recover(&self.pending_archive_ops);
            q.clear();
            q.shrink_to_fit();
        }
        self.cancel_mouse_capture(true);
        self.drag_state = None;
        self.drag_drop_target = None;
        self.dragging_scrollbar = None;
        self.hover_hit = None;
        self.hover_row = None;
        self.tracking_mouse = false;
        self.pending_icon_hydrate = false;
        self.status_msg = None;
        self.focus = InputFocus::None;
        self.dismiss_ctx_menu();
        self.disarm_confirm();
        self.watcher = None;
        self.viewport.set_scroll(0.0);
        self.drives.clear();
        self.drives.shrink_to_fit();
        self.hit_spots.clear();
        self.hit_spots.shrink_to_fit();
        self.current_crumbs.clear();
        self.current_crumbs.shrink_to_fit();
        let placeholder_id = self.alloc_tab_id();
        self.tabs = vec![ExplorerTab::new_unloaded(placeholder_id, Location::ThisPc)];
        self.tabs.shrink_to_fit();
        self.active_tab = 0;
        self.backdrop = None;
        self.backdrop_mon = 0;
        self.backdrop_dpi = 0.0;
        self.shell_icons.clear_for_standby();
        self.text.trim_to(0);
        self.surface.clear_texture_cache();
        // Shrink DXGI swapchain backbuffers to 1x1 while hidden to minimize standby VRAM.
        let _ = self.surface.resize(1, 1);
        // Defer ShowWindow(SW_HIDE) until after APP.borrow_mut() is released.
        self.pending_visibility = Some(PendingVisibility::Hide);
        macdock_glass::gpu::trim_gpu();
        macdock_glass::gpu::trim_process_working_set();
    }

    fn wake_for_location(&mut self, loc: Location) {
        self.standby = false;
        if self.pending_visibility == Some(PendingVisibility::Hide) {
            self.pending_visibility = None;
        }
        self.cancel_mouse_capture(true);
        self.hover_hit = None;
        self.hover_row = None;
        self.tracking_mouse = false;
        self.pending_icon_hydrate = false;
        self.status_msg = None;
        self.viewport.set_scroll(0.0);

        let mut rc = RECT::default();
        if unsafe { GetClientRect(self.hwnd, &mut rc) }.is_ok() {
            let w = (rc.right - rc.left).max(1) as u32;
            let h = (rc.bottom - rc.top).max(1) as u32;
            self.width = w;
            self.height = h;
        }
        if self.surface.size() != (self.width, self.height) {
            let _ = self.surface.resize(self.width.max(1), self.height.max(1));
        }

        let tab_id = self.alloc_tab_id();
        self.tabs = vec![ExplorerTab::new_unloaded(tab_id, loc)];
        self.active_tab = 0;
        self.start_tab_reload(0, true, true);
        self.location_changed();
        self.ensure_backdrop(true);
    }

    fn close_tab(&mut self, idx: usize) {
        if self.tabs.len() <= 1 {
            if self.smoke_only {
                unsafe {
                    let _ = PostMessageW(self.hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
                }
            } else {
                self.enter_standby();
            }
            return;
        }
        if idx < self.tabs.len() {
            let mut removed = self.tabs.remove(idx);
            removed.invalidate_reload();
            if self.active_tab >= self.tabs.len() {
                self.active_tab = self.tabs.len() - 1;
            } else if idx < self.active_tab {
                self.active_tab -= 1;
            }
            self.location_changed();
        }
    }

    fn navigate_current(&mut self, loc: Location) {
        let refresh_drives = matches!(loc, Location::ThisPc);
        self.tab_mut().prepare_navigate(loc, true);
        self.start_tab_reload(self.active_tab, true, refresh_drives);
        self.location_changed();
    }

    fn go_back_current(&mut self) -> bool {
        if self.tab_mut().prepare_go_back() {
            let refresh_drives = matches!(self.tab().location, Location::ThisPc);
            self.start_tab_reload(self.active_tab, true, refresh_drives);
            self.location_changed();
            true
        } else {
            false
        }
    }

    fn go_forward_current(&mut self) -> bool {
        if self.tab_mut().prepare_go_forward() {
            let refresh_drives = matches!(self.tab().location, Location::ThisPc);
            self.start_tab_reload(self.active_tab, true, refresh_drives);
            self.location_changed();
            true
        } else {
            false
        }
    }

    fn refresh_current(&mut self) {
        self.cancel_drag();
        self.disarm_confirm();
        self.start_tab_reload(self.active_tab, false, true);
        self.sync_watcher();
    }

    fn refresh_current_on_fs_change(&mut self) {
        match decide_fs_change_reload(
            matches!(self.tab().location, Location::Dir(_)),
            self.tab().reload_in_flight,
        ) {
            FsChangeReloadAction::Ignore => {}
            FsChangeReloadAction::DeferDirty => {
                self.tab_mut().reload_dirty = true;
            }
            FsChangeReloadAction::StartNow => {
                self.cancel_drag();
                self.disarm_confirm();
                self.start_tab_reload(self.active_tab, false, false);
            }
        }
    }

    fn apply_search(&mut self) {
        self.cancel_drag();
        self.disarm_confirm();
        let show_hidden = self.show_hidden;
        self.tab_mut().rebuild_filter(show_hidden);
        self.sanitize_active_tab_ui_state();
    }

    fn has_fresh_internal_clipboard(&self) -> bool {
        let Some(ref clip) = self.clipboard else {
            return false;
        };
        if clip.paths.is_empty() {
            return false;
        }
        match self.clipboard_seq {
            Some(seq) => clipboard_sequence_number() == seq,
            None => true,
        }
    }

    fn has_any_clipboard_files(&self) -> bool {
        has_system_clipboard_files() || self.has_fresh_internal_clipboard()
    }

    fn process_ipc_queue(&mut self) {
        let cmds: Vec<IpcCommand> = lock_recover(&self.ipc_queue).drain(..).collect();
        if cmds.is_empty() {
            return;
        }
        let mut need_present = false;
        let mut need_show = false;
        for cmd in cmds {
            match cmd {
                IpcCommand::OpenPath { path, new_tab } => {
                    let clean_path = sanitize_cli_path_arg(&path);
                    let loc = if clean_path.is_empty() {
                        Location::ThisPc
                    } else {
                        resolve_user_location(&clean_path).unwrap_or(Location::ThisPc)
                    };
                    if self.standby {
                        self.wake_for_location(loc);
                    } else if new_tab {
                        self.open_new_tab(loc);
                    } else {
                        self.navigate_current(loc);
                    }
                    need_present = true;
                    need_show = true;
                }
                IpcCommand::OpenRecycleBin { new_tab } => {
                    if self.standby {
                        self.wake_for_location(Location::RecycleBin);
                    } else if let Some(existing_idx) = self
                        .tabs
                        .iter()
                        .position(|t| matches!(t.location, Location::RecycleBin))
                    {
                        self.active_tab = existing_idx;
                        self.focus = InputFocus::None;
                        self.dismiss_ctx_menu();
                        self.refresh_current();
                    } else if new_tab {
                        self.open_new_tab(Location::RecycleBin);
                    } else {
                        self.navigate_current(Location::RecycleBin);
                    }
                    need_present = true;
                    need_show = true;
                }
                IpcCommand::Activate => {
                    if self.standby {
                        self.wake_for_location(Location::ThisPc);
                    }
                    need_present = true;
                    need_show = true;
                }
                IpcCommand::Ping => {}
                IpcCommand::ThemeSync { dark_mode } => {
                    self.dark_mode = dark_mode;
                    if !self.standby {
                        need_present = true;
                    }
                }
                IpcCommand::Shutdown => unsafe {
                    let _ = PostMessageW(self.hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
                },
                IpcCommand::ShutdownIfHidden => {
                    if self.standby {
                        unsafe {
                            let _ = PostMessageW(self.hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
                        }
                    }
                }
            }
        }
        if need_present {
            self.render();
        }
        if need_show {
            // Defer ShowWindow/SetForegroundWindow until after APP.borrow_mut() is released.
            self.pending_visibility = Some(PendingVisibility::ShowForeground);
        }
    }

    fn ink(&self) -> [u8; 3] {
        if self.dark_mode {
            [248, 250, 255]
        } else {
            [18, 22, 30]
        }
    }

    fn muted(&self) -> [u8; 3] {
        if self.dark_mode {
            [188, 198, 218]
        } else {
            [72, 82, 98]
        }
    }

    fn surface_fill(&self, alpha: f32) -> [f32; 4] {
        if self.dark_mode {
            [1.0, 1.0, 1.0, alpha]
        } else {
            [0.06, 0.08, 0.14, alpha]
        }
    }

    fn draw_text(&mut self, s: &str, px: u32, weight: i32, pos: (f32, f32), rgb: [u8; 3], alpha: f32) -> f32 {
        if let Some(m) = self.text.get_or_rasterize(s, px, weight) {
            self.surface.push_text_ct(&m, pos.0, pos.1, rgb, alpha);
            m.w as f32
        } else {
            0.0
        }
    }

    fn draw_text_right(&mut self, s: &str, px: u32, weight: i32, right_pos: (f32, f32), rgb: [u8; 3], alpha: f32) {
        if let Some(m) = self.text.get_or_rasterize(s, px, weight) {
            self.surface.push_text_ct(&m, right_pos.0 - m.w as f32, right_pos.1, rgb, alpha);
        }
    }

    fn draw_icon(&mut self, glyph: &str, px: u32, x: f32, y: f32, rgb: [u8; 3], alpha: f32) -> f32 {
        if let Some(m) = self.text.get_fluent_icon(glyph, px) {
            self.surface.push_text_ct(&m, x, y, rgb, alpha);
            m.w as f32
        } else {
            0.0
        }
    }

    fn draw_icon_centered(&mut self, glyph: &str, px: u32, r: RectF, rgb: [u8; 3], alpha: f32) {
        if let Some(m) = self.text.get_fluent_icon(glyph, px) {
            self.surface.push_text_ct(
                &m,
                r.x + (r.w - m.w as f32) * 0.5,
                r.y + (r.h - m.h as f32) * 0.5,
                rgb,
                alpha,
            );
        }
    }

    fn row_height_px(&self) -> f32 {
        match self.density {
            ViewDensity::Comfortable => (32.0 * self.dpi).round(),
            ViewDensity::Compact => (24.0 * self.dpi).round(),
            ViewDensity::Grid => (124.0 * self.dpi).round(),
        }
    }

    fn hit_test_file_item(&self, x: f32, y: f32) -> Option<usize> {
        if matches!(self.tab().location, Location::ThisPc) || !self.list_rect.contains(x, y) {
            return None;
        }
        if self.density == ViewDensity::Grid {
            self.grid_metrics
                .hit_test(x - self.list_rect.x, y - self.list_rect.y, self.viewport.scroll_y)
        } else {
            self.viewport.hit_test(y - self.list_rect.y)
        }
    }

    fn cancel_drag(&mut self) {
        if self.drag_state.take().is_some() {
            unsafe {
                let _ = ReleaseCapture();
            }
        }
        self.drag_drop_target = None;
    }

    /// Clear both file-drag and scrollbar-drag capture states, optionally releasing OS mouse capture.
    fn cancel_mouse_capture(&mut self, release_os_capture: bool) -> bool {
        let had_drag = self.drag_state.take().is_some();
        let had_scroll = self.dragging_scrollbar.take().is_some();
        self.drag_drop_target = None;
        if release_os_capture && (had_drag || had_scroll) {
            unsafe {
                let _ = ReleaseCapture();
            }
        }
        had_drag || had_scroll
    }

    fn enqueue_shell_op(&mut self, op: PendingShellOp) {
        if self.modal_op_in_flight || self.pending_shell_op.is_some() {
            self.set_status("已有文件操作正在进行中");
            return;
        }
        self.pending_shell_op = Some(op);
    }

    fn update_drag_target(&mut self) {
        self.drag_drop_target = self.drag_state.as_ref().filter(|drag| drag.active).and_then(|drag| {
            self.resolve_drop_target(drag.cur_x, drag.cur_y, &drag.paths)
        });
    }

    fn is_valid_drop_dir(&self, target_dir: &Path, dragged_paths: &[PathBuf], allow_current_dir: bool) -> bool {
        let current_dir = match &self.tab().location {
            Location::Dir(cur) => Some(cur.as_path()),
            _ => None,
        };
        is_valid_drop_dir_paths(target_dir, current_dir, dragged_paths, allow_current_dir)
    }

    fn resolve_drop_target(&self, x: f32, y: f32, dragged_paths: &[PathBuf]) -> Option<DropTarget> {
        if let Some((id, _)) = self.hit_spots.iter().rev().find(|(_, r)| r.contains(x, y)) {
            match *id {
                HitId::Breadcrumb(ci) => {
                    if let Some((_, Location::Dir(dir))) = self.current_crumbs.get(ci) {
                        if self.is_valid_drop_dir(dir, dragged_paths, false) {
                            return Some(DropTarget::Breadcrumb(ci, dir.clone()));
                        }
                    }
                }
                HitId::SidebarPlace(i) => {
                    if let Some(p) = self.places.get(i) {
                        if let QuickTarget::Location(Location::Dir(dir)) = &p.target {
                            if self.is_valid_drop_dir(dir, dragged_paths, false) {
                                return Some(DropTarget::SidebarPlace(i, dir.clone()));
                            }
                        }
                    }
                }
                HitId::SidebarDrive(i) => {
                    if let Some(d) = self.drives.get(i) {
                        let dir = PathBuf::from(&d.root);
                        if self.is_valid_drop_dir(&dir, dragged_paths, false) {
                            return Some(DropTarget::SidebarDrive(i, dir));
                        }
                    }
                }
                _ => {}
            }
        }

        if let Some(item_idx) = self.hit_test_file_item(x, y) {
            if let Some(entry) = self
                .tab()
                .filtered
                .get(item_idx)
                .and_then(|&eidx| self.tab().entries.get(eidx))
            {
                if entry.is_dir && self.is_valid_drop_dir(&entry.path, dragged_paths, true) {
                    return Some(DropTarget::Row(item_idx, entry.path.clone()));
                }
            }
        }
        None
    }

    fn render(&mut self) {
        if self.standby {
            return;
        }
        let dpi = self.dpi;
        let w = self.width as f32;
        let h = self.height as f32;
        if w < 32.0 || h < 32.0 {
            return;
        }

        if self.danger_confirm.as_ref().is_some_and(|c| !self.is_confirm_armed(c.kind)) {
            self.disarm_confirm();
        }

        if self
            .status_msg
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() >= Duration::from_secs(4))
        {
            self.status_msg = None;
        }

        self.hit_spots.clear();
        self.scrollbar_thumb = None;
        self.shell_icons.begin_frame();
        self.surface.begin_frame();

        let (wx, wy) = self.surface.origin();
        let (bd_xform, has_bd) = match self.backdrop.as_ref() {
            Some(b) => (b.xform_for_window(wx, wy), 1.0),
            None => ([0.0, 0.0, 1.0, 1.0], 0.0),
        };
        let bleed = (28.0 * dpi).round();
        let plate = PlateParams {
            win_size: [w, h],
            plate_pos: [-bleed, -bleed],
            plate_size: [w + bleed * 2.0, h + bleed * 2.0],
            plate_radius: 0.0,
            dpi,
            tint_rgba: if self.dark_mode {
                [0.05, 0.07, 0.11, 0.62]
            } else {
                [0.97, 0.98, 1.0, 0.66]
            },
            lens_pos: [w * 0.5, 0.0],
            lens_power: 0.0,
            plate_alpha: 1.0,
            bd_xform,
            has_backdrop: has_bd,
            dark_mode: if self.dark_mode { 1.0 } else { 0.0 },
            frost_strength: 0.44,
            bevel_scale: 0.35,
            shadow_scale: 0.0,
            shadow_alpha: 0.0,
            _plate_pad: [0.0, 0.0],
        };

        let ink = self.ink();
        let muted = self.muted();
        let pad = (12.0 * dpi).round();
        let tabbar_h = (42.0 * dpi).round();
        let nav_h = (40.0 * dpi).round();
        let act_h = (34.0 * dpi).round();
        let status_h = (28.0 * dpi).round();

        let font_xs = (10.5 * dpi).round() as u32;
        let font_sm = (11.5 * dpi).round() as u32;
        let ico_sm = (13.0 * dpi).round() as u32;
        let ico_md = (15.0 * dpi).round() as u32;

        // =========================================================================
        // 1. Open Borderless Titlebar + Multi-Tab Strip (ZERO boxes / pill borders)
        // =========================================================================
        let btn_w = (36.0 * dpi).round();
        let btn_h = (28.0 * dpi).round();
        let btn_y = ((tabbar_h - btn_h) * 0.5).round();
        let is_max = unsafe { IsZoomed(self.hwnd).as_bool() };
        let mut bx = w - pad - btn_w;
        for (id, glyph, danger) in [
            (HitId::WinClose, "\u{E8BB}", true),
            (HitId::WinMax, if is_max { "\u{E923}" } else { "\u{E922}" }, false),
            (HitId::WinMin, "\u{E921}", false),
        ] {
            let r = RectF { x: bx, y: btn_y, w: btn_w, h: btn_h };
            let hov = self.hover_hit == Some(id);
            if hov {
                let bg = if danger {
                    [0.86, 0.22, 0.28, 0.88]
                } else {
                    self.surface_fill(0.12)
                };
                self.surface.push_rrect(r.x, r.y, r.w, r.h, 6.0 * dpi, bg, 0.0, 0.0);
            }
            let col = if hov && danger { [255, 255, 255] } else { ink };
            self.draw_icon_centered(glyph, (11.0 * dpi).round() as u32, r, col, 0.92);
            self.hit_spots.push((id, r));
            bx -= btn_w + (2.0 * dpi).round();
        }

        // App icon on top-left
        self.draw_icon(
            "\u{E8B7}",
            ico_md,
            pad + (2.0 * dpi).round(),
            ((tabbar_h - ico_md as f32) * 0.5).round(),
            [246, 196, 83],
            1.0,
        );
        let tabs_start_x = pad + (26.0 * dpi).round();
        let tabs_max_x = bx - (42.0 * dpi).round();
        let tab_h = tabbar_h;
        let tab_y = 0.0;
        let tab_gap = (4.0 * dpi).round();
        let tab_count = self.tabs.len().max(1);
        let avail_tabs_w = (tabs_max_x - tabs_start_x).max(80.0 * dpi);
        let tab_w = ((avail_tabs_w - tab_gap * tab_count as f32) / tab_count as f32)
            .clamp(92.0 * dpi, 188.0 * dpi)
            .floor();

        let mut tx = tabs_start_x;
        let tab_meta: Vec<(String, &'static str, [u8; 3])> = self
            .tabs
            .iter()
            .map(|t| {
                let (ico, col) = match &t.location {
                    Location::ThisPc => ("\u{E7F4}", [96, 185, 255]),
                    Location::RecycleBin => ("\u{E74D}", [148, 163, 184]),
                    Location::Dir(_) => ("\u{E8B7}", [246, 196, 83]),
                    Location::ZipArchive(_) => ("\u{F012}", [192, 148, 255]),
                };
                (t.location.title(), ico, col)
            })
            .collect();

        for (i, (title, ico, accent)) in tab_meta.into_iter().enumerate() {
            if tx + tab_w > tabs_max_x + (10.0 * dpi) {
                break;
            }
            let r = RectF { x: tx, y: tab_y, w: tab_w, h: tab_h };
            let active = i == self.active_tab;
            let hov = self.hover_hit == Some(HitId::Tab(i));
            if i > 0 {
                self.surface.push_rrect(
                    r.x - (tab_gap * 0.5).round(),
                    (11.0 * dpi).round(),
                    1.0,
                    tab_h - (22.0 * dpi).round(),
                    0.0,
                    self.surface_fill(0.09),
                    0.0,
                    0.0,
                );
            }
            if active || hov {
                self.surface.push_rrect(
                    r.x + 2.0,
                    (7.0 * dpi).round(),
                    r.w - 4.0,
                    r.h - (14.0 * dpi).round(),
                    6.0 * dpi,
                    self.surface_fill(if active { 0.10 } else { 0.06 }),
                    0.0,
                    0.0,
                );
            }
            self.draw_icon(
                ico,
                ico_sm,
                r.x + (8.0 * dpi).round(),
                ((tab_h - ico_sm as f32) * 0.5).round(),
                if active { accent } else { muted },
                1.0,
            );
            let max_c = ((r.w - 48.0 * dpi) / (7.5 * dpi)).max(4.0) as usize;
            let lbl = truncate_str(&title, max_c);
            if let Some(m) = self.text.get_or_rasterize(&lbl, font_sm, if active { 600 } else { 400 }) {
                self.surface.push_text_ct(
                    &m,
                    r.x + (26.0 * dpi).round(),
                    ((tab_h - m.h as f32) * 0.5).round(),
                    if active { ink } else { muted },
                    1.0,
                );
            }
            self.hit_spots.push((HitId::Tab(i), r));

            // Close button inside tab (borderless, soft hover only)
            let cr = RectF {
                x: r.x + r.w - (22.0 * dpi).round(),
                y: ((tab_h - (18.0 * dpi).round()) * 0.5).round(),
                w: (18.0 * dpi).round(),
                h: (18.0 * dpi).round(),
            };
            let chov = self.hover_hit == Some(HitId::TabClose(i));
            if chov {
                self.surface
                    .push_rrect(cr.x, cr.y, cr.w, cr.h, 5.0 * dpi, self.surface_fill(0.16), 0.0, 0.0);
            }
            self.draw_icon_centered(
                "\u{E711}",
                (9.0 * dpi).round() as u32,
                cr,
                if chov { ink } else { muted },
                if active || hov || chov { 0.88 } else { 0.45 },
            );
            self.hit_spots.push((HitId::TabClose(i), cr));

            tx += tab_w + tab_gap;
        }

        // `+` New Tab button (borderless, soft hover fill only)
        let new_sz = (28.0 * dpi).round();
        let new_r = RectF {
            x: tx + (2.0 * dpi).round(),
            y: ((tabbar_h - new_sz) * 0.5).round(),
            w: new_sz,
            h: new_sz,
        };
        let new_hov = self.hover_hit == Some(HitId::NewTab);
        if new_hov {
            self.surface
                .push_rrect(new_r.x, new_r.y, new_r.w, new_r.h, 6.0 * dpi, self.surface_fill(0.12), 0.0, 0.0);
        }
        self.draw_icon_centered("\u{E710}", (11.5 * dpi).round() as u32, new_r, if new_hov { ink } else { muted }, 0.92);
        self.hit_spots.push((HitId::NewTab, new_r));

        // 1px hairline divider below titlebar
        self.surface
            .push_rrect(pad, tabbar_h, w - pad * 2.0, 1.0, 0.0, self.surface_fill(0.11), 0.0, 0.0);

        // =========================================================================
        // 2. Open Navigation + Underline Breadcrumb Address Bar + Underline Search
        // =========================================================================
        let nav_y = tabbar_h + (2.0 * dpi).round();
        let nav_btn = (30.0 * dpi).round();
        let nav_by = nav_y + ((nav_h - nav_btn) * 0.5).round();
        let mut nx = pad;

        let can_back = self.tab().can_back();
        let can_fwd = self.tab().can_forward();
        let can_up = self.tab().location.parent().is_some();

        for (id, glyph, enabled) in [
            (HitId::NavBack, "\u{E72B}", can_back),
            (HitId::NavForward, "\u{E72A}", can_fwd),
            (HitId::NavUp, "\u{E74A}", can_up),
            (HitId::NavRefresh, "\u{E72C}", true),
        ] {
            let r = RectF { x: nx, y: nav_by, w: nav_btn, h: nav_btn };
            let hov = enabled && self.hover_hit == Some(id);
            if hov {
                self.surface
                    .push_rrect(r.x, r.y, r.w, r.h, 6.0 * dpi, self.surface_fill(0.12), 0.0, 0.0);
            }
            self.draw_icon_centered(
                glyph,
                ico_sm,
                r,
                if enabled { ink } else { muted },
                if enabled { 0.95 } else { 0.36 },
            );
            if enabled {
                self.hit_spots.push((id, r));
            }
            nx += nav_btn + (2.0 * dpi).round();
        }

        // Right-aligned open underline live search field (NO pill/box)
        let search_w = (220.0 * dpi).min((w * 0.25).max(140.0 * dpi)).round();
        let search_r = RectF {
            x: w - pad - search_w,
            y: nav_by,
            w: search_w,
            h: nav_btn,
        };
        let search_q = self.tab().search.clone();
        let search_focused = matches!(self.focus, InputFocus::SearchBox { .. });
        let search_active = search_focused || !search_q.is_empty();
        let s_line_col = if search_active {
            [0.24, 0.72, 1.0, 0.85]
        } else {
            self.surface_fill(0.18)
        };
        self.surface.push_rrect(
            search_r.x,
            search_r.y + search_r.h - 1.5,
            search_r.w,
            if search_active { 1.5 } else { 1.0 },
            0.0,
            s_line_col,
            0.0,
            0.0,
        );
        self.draw_icon(
            "\u{E721}",
            ico_sm,
            search_r.x + (4.0 * dpi).round(),
            search_r.y + ((search_r.h - ico_sm as f32) * 0.5).round(),
            if search_active { [88, 198, 255] } else { muted },
            0.9,
        );
        let (s_txt, s_col) = if let InputFocus::SearchBox { ref input } = self.focus {
            if input.buf.is_empty() {
                ("输入关键字筛选|".to_string(), muted)
            } else {
                (input.display_with_caret(20), ink)
            }
        } else if search_q.is_empty() {
            ("筛选当前文件夹… (Ctrl+F)".to_string(), muted)
        } else {
            (truncate_str(&search_q, 20), ink)
        };
        if let Some(m) = self.text.get_or_rasterize(&s_txt, font_sm, 400) {
            self.surface.push_text_ct(
                &m,
                search_r.x + (24.0 * dpi).round(),
                search_r.y + (search_r.h - m.h as f32) * 0.5,
                s_col,
                1.0,
            );
        }
        self.hit_spots.push((HitId::SearchBox, search_r));
        if !search_q.is_empty() {
            let clr = RectF {
                x: search_r.x + search_r.w - (22.0 * dpi).round(),
                y: search_r.y,
                w: (22.0 * dpi).round(),
                h: search_r.h,
            };
            self.draw_icon_centered("\u{E711}", (10.0 * dpi).round() as u32, clr, muted, 0.9);
            self.hit_spots.push((HitId::ClearSearch, clr));
        }

        // Open Underline Address / Breadcrumb Bar (NO surrounding box!)
        let addr_x = nx + (8.0 * dpi).round();
        let addr_w = (search_r.x - addr_x - (14.0 * dpi).round()).max(120.0 * dpi);
        let addr_r = RectF { x: addr_x, y: nav_by, w: addr_w, h: nav_btn };
        let addr_editing = matches!(self.focus, InputFocus::AddressBar { .. });
        self.surface.push_rrect(
            addr_r.x,
            addr_r.y + addr_r.h - 1.5,
            addr_r.w,
            if addr_editing { 1.5 } else { 1.0 },
            0.0,
            if addr_editing {
                [0.24, 0.72, 1.0, 0.88]
            } else {
                self.surface_fill(0.16)
            },
            0.0,
            0.0,
        );
        self.hit_spots.push((HitId::AddressBarBlank, addr_r));

        if let InputFocus::AddressBar { ref input } = self.focus {
            let display = input.display_with_caret(86);
            if let Some(m) = self.text.get_or_rasterize(&display, font_sm, 500) {
                self.surface.push_text_ct(
                    &m,
                    addr_r.x + (6.0 * dpi).round(),
                    addr_r.y + (addr_r.h - m.h as f32) * 0.5,
                    ink,
                    1.0,
                );
            }
        } else {
            self.current_crumbs = breadcrumbs(&self.tab().location);
            let crumbs = self.current_crumbs.clone();
            self.surface
                .push_scissor(addr_r.x, addr_r.y, addr_r.w, addr_r.h);
            let mut cx = addr_r.x + (2.0 * dpi).round();
            let crumb_h = addr_r.h - (6.0 * dpi).round();
            let crumb_y = addr_r.y + (3.0 * dpi).round();
            for (ci, (lbl, _)) in crumbs.iter().enumerate() {
                if ci > 0 {
                    let sep_w = self.draw_text("›", font_sm, 400, (cx, crumb_y + (3.0 * dpi).round()), muted, 0.65);
                    cx += sep_w + (4.0 * dpi).round();
                }
                let trunc_lbl = truncate_str(lbl, 22);
                let text_w = self
                    .text
                    .get_or_rasterize(&trunc_lbl, font_sm, 500)
                    .map(|m| m.w as f32)
                    .unwrap_or(32.0 * dpi);
                let cw = text_w + (10.0 * dpi).round();
                let cr = RectF { x: cx, y: crumb_y, w: cw, h: crumb_h };
                let is_last = ci + 1 == crumbs.len();
                let is_drop = matches!(self.drag_drop_target, Some(DropTarget::Breadcrumb(di, _)) if di == ci);
                let hov = self.hover_hit == Some(HitId::Breadcrumb(ci));
                if is_drop {
                    self.surface
                        .push_rrect(cr.x, cr.y, cr.w, cr.h, 6.0 * dpi, [0.18, 0.64, 1.0, 0.36], 0.0, 0.0);
                    self.surface.push_rrect(
                        cr.x,
                        cr.y + cr.h - 2.0,
                        cr.w,
                        2.0,
                        1.0,
                        [0.32, 0.82, 1.0, 0.95],
                        0.0,
                        0.0,
                    );
                } else if hov {
                    self.surface
                        .push_rrect(cr.x, cr.y, cr.w, cr.h, 6.0 * dpi, self.surface_fill(0.12), 0.0, 0.0);
                }
                if let Some(m) = self.text.get_or_rasterize(&trunc_lbl, font_sm, if is_last { 600 } else { 400 }) {
                    self.surface.push_text_ct(
                        &m,
                        cr.x + (5.0 * dpi).round(),
                        cr.y + (cr.h - m.h as f32) * 0.5,
                        if is_last { ink } else { muted },
                        1.0,
                    );
                }
                if cr.x + cr.w <= addr_r.x + addr_r.w {
                    self.hit_spots.push((HitId::Breadcrumb(ci), cr));
                }
                cx += cw + (2.0 * dpi).round();
                if cx > addr_r.x + addr_r.w - (12.0 * dpi) {
                    break;
                }
            }
            self.surface.pop_scissor();
        }

        // =========================================================================
        // 3. Open Borderless Action Toolbar Strip (ZERO boxes wrapping text!)
        // =========================================================================
        let act_y = nav_y + nav_h + (2.0 * dpi).round();
        let act_bh = (28.0 * dpi).round();
        let act_by = act_y + ((act_h - act_bh) * 0.5).round();
        let in_dir = matches!(self.tab().location, Location::Dir(_));
        let in_zip = matches!(self.tab().location, Location::ZipArchive(_));
        let in_recycle = matches!(self.tab().location, Location::RecycleBin);
        let has_sel = !self.tab().selected_names.is_empty();
        let has_any_recycle = !self.tab().recycle_entries.is_empty() || self.tab().recycle_summary.0 > 0;
        let has_clip = self.has_any_clipboard_files();
        let arm_perm_del = self.is_confirm_armed(DangerConfirmKind::PermanentDelete);
        let arm_empty_rb = self.is_confirm_armed(DangerConfirmKind::EmptyRecycleBin);

        let mut ax = pad;
        let mut push_act = |this: &mut Self, id: HitId, icon: &str, label: &str, enabled: bool, active: bool, danger: bool| {
            let tw = this
                .text
                .get_or_rasterize(label, font_xs, 500)
                .map(|m| m.w as f32)
                .unwrap_or(40.0 * dpi);
            let bw = tw + (26.0 * dpi).round();
            let r = RectF { x: ax, y: act_by, w: bw, h: act_bh };
            let hov = enabled && this.hover_hit == Some(id);
            let armed_danger = enabled && danger && active;
            if armed_danger {
                let bg = if hov {
                    [0.94, 0.20, 0.25, 0.96]
                } else {
                    [0.86, 0.22, 0.28, 0.88]
                };
                this.surface.push_rrect(r.x, r.y, r.w, r.h, 6.0 * dpi, bg, 0.0, 0.0);
            } else if hov {
                let bg = if danger {
                    [0.86, 0.24, 0.28, 0.82]
                } else {
                    this.surface_fill(0.11)
                };
                this.surface.push_rrect(r.x, r.y, r.w, r.h, 6.0 * dpi, bg, 0.0, 0.0);
            }
            let col = if !enabled {
                muted
            } else if armed_danger || (danger && hov) {
                [255, 255, 255]
            } else if active {
                [88, 198, 255]
            } else if danger {
                [255, 132, 132]
            } else {
                ink
            };
            let alpha = if enabled { 1.0 } else { 0.36 };
            let ix = r.x + (6.0 * dpi).round();
            let iw = this.draw_icon(
                icon,
                (12.0 * dpi).round() as u32,
                ix,
                r.y + ((r.h - 12.0 * dpi) * 0.5).round(),
                col,
                alpha,
            );
            if let Some(m) = this.text.get_or_rasterize(label, font_xs, if active { 600 } else { 500 }) {
                this.surface.push_text_ct(
                    &m,
                    ix + iw + (5.0 * dpi).round(),
                    r.y + (r.h - m.h as f32) * 0.5,
                    col,
                    alpha,
                );
            }
            if active && enabled && !danger {
                let ul_w = (r.w - (14.0 * dpi).round()).max(16.0 * dpi);
                let ul_h = (2.0 * dpi).round().max(2.0);
                this.surface.push_rrect(
                    r.x + (r.w - ul_w) * 0.5,
                    r.y + r.h - ul_h,
                    ul_w,
                    ul_h,
                    ul_h * 0.5,
                    [0.24, 0.72, 1.0, 0.95],
                    0.0,
                    0.0,
                );
            }
            if enabled {
                this.hit_spots.push((id, r));
            }
            ax += bw + (4.0 * dpi).round();
        };

        if in_recycle {
            push_act(self, HitId::ActRestore, "\u{E777}", "还原选中", has_sel, false, false);
            push_act(self, HitId::ActRestoreAll, "\u{E72C}", "全部还原", has_any_recycle, false, false);
            push_act(
                self,
                HitId::ActPermanentDelete,
                "\u{E74D}",
                if arm_perm_del { "确认永久删除?" } else { "永久删除" },
                has_sel,
                arm_perm_del,
                true,
            );
            push_act(
                self,
                HitId::ActEmptyRecycleBin,
                "\u{E74D}",
                if arm_empty_rb { "确认清空?" } else { "清空回收站" },
                has_any_recycle,
                arm_empty_rb,
                true,
            );
            push_act(self, HitId::ActNativeRecycleBin, "\u{E8A7}", "原生回收站", true, false, false);
        } else if in_zip {
            push_act(self, HitId::ActExtractZip, "\u{E896}", "解压到文件夹", true, true, false);
            push_act(self, HitId::ActOpenExternal, "\u{E8A7}", "用默认程序打开", true, false, false);
        } else {
            push_act(self, HitId::ActNewFolder, "\u{E8F4}", "新建文件夹", in_dir, false, false);
            push_act(self, HitId::ActRename, "\u{E8AC}", "重命名", in_dir && has_sel, false, false);
            push_act(self, HitId::ActCopy, "\u{E8C8}", "复制", in_dir && has_sel, false, false);
            push_act(self, HitId::ActPaste, "\u{E77F}", "粘贴", in_dir && has_clip, false, false);
            push_act(self, HitId::ActDelete, "\u{E74D}", "删除", in_dir && has_sel, false, true);
            push_act(self, HitId::ActProperties, "\u{E946}", "属性", in_dir && has_sel, false, false);
            push_act(self, HitId::ActTerminal, "\u{E756}", "终端", in_dir, false, false);
        }
        if !in_recycle {
            push_act(
                self,
                HitId::ActToggleHidden,
                "\u{ED1A}",
                if self.show_hidden { "隐藏项:开" } else { "隐藏项:关" },
                true,
                self.show_hidden,
                false,
            );
        }
        let (dens_icon, dens_label) = match self.density {
            ViewDensity::Comfortable => ("\u{E8FD}", "舒适"),
            ViewDensity::Compact => ("\u{E8FD}", "紧凑"),
            ViewDensity::Grid => ("\u{F0E2}", "缩略图网格"),
        };
        push_act(
            self,
            HitId::ActToggleDensity,
            dens_icon,
            dens_label,
            true,
            self.density != ViewDensity::Comfortable,
            false,
        );

        // Right-aligned borderless escape hatch: Open in Native Explorer
        let nat_lbl = "原生资源管理器";
        let nat_tw = self
            .text
            .get_or_rasterize(nat_lbl, font_xs, 400)
            .map(|m| m.w as f32)
            .unwrap_or(76.0 * dpi);
        let nat_w = nat_tw + (26.0 * dpi).round();
        let nat_r = RectF {
            x: w - pad - nat_w,
            y: act_by,
            w: nat_w,
            h: act_bh,
        };
        if nat_r.x > ax + (6.0 * dpi) {
            let nhov = self.hover_hit == Some(HitId::ActNativeExplorer);
            if nhov {
                self.surface
                    .push_rrect(nat_r.x, nat_r.y, nat_r.w, nat_r.h, 6.0 * dpi, self.surface_fill(0.11), 0.0, 0.0);
            }
            let nx0 = nat_r.x + (6.0 * dpi).round();
            let niw = self.draw_icon(
                "\u{E8A7}",
                (12.0 * dpi).round() as u32,
                nx0,
                nat_r.y + ((nat_r.h - 12.0 * dpi) * 0.5).round(),
                if nhov { ink } else { muted },
                1.0,
            );
            if let Some(m) = self.text.get_or_rasterize(nat_lbl, font_xs, 400) {
                self.surface.push_text_ct(
                    &m,
                    nx0 + niw + (5.0 * dpi).round(),
                    nat_r.y + (nat_r.h - m.h as f32) * 0.5,
                    if nhov { ink } else { muted },
                    1.0,
                );
            }
            self.hit_spots.push((HitId::ActNativeExplorer, nat_r));
        }

        // 1px hairline divider below action toolbar
        let div_y = act_y + act_h + (2.0 * dpi).round();
        self.surface
            .push_rrect(pad, div_y, w - pad * 2.0, 1.0, 0.0, self.surface_fill(0.11), 0.0, 0.0);

        // =========================================================================
        // 4. Open Split Body: Left Sidebar | 1px Hairline | Right Content Pane
        // =========================================================================
        let body_y = div_y + (2.0 * dpi).round();
        let body_h = (h - body_y - status_h - (2.0 * dpi).round()).max(100.0);
        let side_w = (206.0 * dpi).min((w * 0.27).max(164.0 * dpi)).round();
        let gap = (12.0 * dpi).round();

        let side_r = RectF { x: pad, y: body_y, w: side_w, h: body_h };
        let main_r = RectF {
            x: side_r.x + side_r.w + gap,
            y: body_y,
            w: (w - pad * 2.0 - side_w - gap).max(200.0),
            h: body_h,
        };

        // Single crisp 1px vertical hairline divider between sidebar and main content (NO outer boxes!)
        self.surface.push_rrect(
            side_r.x + side_r.w + (gap * 0.5).round(),
            body_y + (4.0 * dpi).round(),
            1.0,
            (body_h - (8.0 * dpi).round()).max(1.0),
            0.0,
            self.surface_fill(0.11),
            0.0,
            0.0,
        );

        self.render_sidebar(side_r);

        match self.tab().location {
            Location::ThisPc => self.render_this_pc(main_r),
            Location::Dir(_) | Location::ZipArchive(_) | Location::RecycleBin => {
                if self.density == ViewDensity::Grid {
                    self.render_file_grid(main_r);
                } else {
                    self.render_file_list(main_r);
                }
            }
        }

        // =========================================================================
        // 5. Open Borderless Bottom Status Bar (+ 1px top hairline)
        // =========================================================================
        let sy = h - status_h;
        self.surface
            .push_rrect(pad, sy, w - pad * 2.0, 1.0, 0.0, self.surface_fill(0.11), 0.0, 0.0);
        let status_left = self.build_status_left();
        self.draw_text(&status_left, font_xs, 400, (pad + (4.0 * dpi).round(), sy + (7.0 * dpi).round()), muted, 0.95);

        if let InputFocus::Rename { ref input, .. } = self.focus {
            let prompt = format!("重命名: {}  (Enter 确认 / Esc 取消)", input.display_with_caret(48));
            self.draw_text_right(&prompt, font_xs, 600, (w - pad - (4.0 * dpi).round(), sy + (7.0 * dpi).round()), [96, 185, 255], 1.0);
        } else if let Some((ref msg, _)) = self.status_msg {
            let msg_copy = msg.clone();
            self.draw_text_right(&msg_copy, font_xs, 500, (w - pad - (4.0 * dpi).round(), sy + (7.0 * dpi).round()), ink, 0.95);
        } else if let Some(right_info) = self.build_status_right() {
            self.draw_text_right(&right_info, font_xs, 400, (w - pad - (4.0 * dpi).round(), sy + (7.0 * dpi).round()), muted, 0.85);
        }

        // =========================================================================
        // 6. Floating Liquid Glass Context Menu & Drag Pill Overlay
        // =========================================================================
        self.render_context_menu(w, h);
        self.render_drag_overlay(w, h);

        let _ = self.surface.present(&[plate], self.backdrop.as_ref());
    }

    fn render_drag_overlay(&mut self, win_w: f32, win_h: f32) {
        let Some(ref drag) = self.drag_state else {
            return;
        };
        if !drag.active || drag.paths.is_empty() {
            return;
        }
        let dpi = self.dpi;
        let is_copy = key_down(VK_CONTROL.0);
        let count = drag.paths.len();
        let target_suffix = self.drag_drop_target.as_ref().map(|t| {
            let d = t.dir();
            let name = d
                .file_name()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .unwrap_or_else(|| d.to_string_lossy().to_string());
            truncate_str(&name, 18)
        });
        let label = match target_suffix {
            Some(dest) if is_copy => format!("Ctrl 复制 {count} 项 → {dest}"),
            Some(dest) => format!("移动 {count} 项 → {dest}"),
            None if is_copy => format!("Ctrl 复制 {count} 项"),
            None => format!("移动 {count} 项"),
        };
        let font_sz = (11.5 * dpi).round() as u32;
        let tw = self
            .text
            .get_or_rasterize(&label, font_sz, 600)
            .map(|m| m.w as f32)
            .unwrap_or(96.0 * dpi);
        let pill_w = tw + (28.0 * dpi).round();
        let pill_h = (28.0 * dpi).round();
        let margin = (8.0 * dpi).round();
        let px = (drag.cur_x + (14.0 * dpi).round()).clamp(margin, (win_w - pill_w - margin).max(margin));
        let py = (drag.cur_y + (14.0 * dpi).round()).clamp(margin, (win_h - pill_h - margin).max(margin));

        let has_target = self.drag_drop_target.is_some();
        let bg = if has_target {
            if is_copy {
                [0.12, 0.56, 0.36, 0.90]
            } else {
                [0.14, 0.50, 0.92, 0.92]
            }
        } else {
            [0.10, 0.12, 0.16, 0.86]
        };
        self.surface
            .push_rrect(px + 2.0, py + 3.0, pill_w, pill_h, 8.0 * dpi, [0.0, 0.0, 0.0, 0.34], 0.0, 0.0);
        self.surface
            .push_rrect(px, py, pill_w, pill_h, 8.0 * dpi, bg, 0.0, 0.0);
        let icon = if is_copy { "\u{E8C8}" } else { "\u{E7C2}" };
        let ico_sz = (12.0 * dpi).round() as u32;
        self.draw_icon(
            icon,
            ico_sz,
            px + (8.0 * dpi).round(),
            py + ((pill_h - ico_sz as f32) * 0.5).round(),
            [255, 255, 255],
            0.96,
        );
        if let Some(m) = self.text.get_or_rasterize(&label, font_sz, 600) {
            self.surface.push_text_ct(
                &m,
                px + (23.0 * dpi).round(),
                py + (pill_h - m.h as f32) * 0.5,
                [255, 255, 255],
                1.0,
            );
        }
    }

    fn render_context_menu(&mut self, win_w: f32, win_h: f32) {
        let Some(menu) = self.ctx_menu.as_ref() else {
            return;
        };
        if menu.items.is_empty() {
            return;
        }
        let items = menu.items.clone();
        let layout = compute_layout(menu.anchor_x, menu.anchor_y, win_w, win_h, self.dpi, &items);
        if layout.item_rects.is_empty() || layout.menu_rect.w <= 0.0 || layout.menu_rect.h <= 0.0 {
            return;
        }
        let dpi = layout.scale;
        let mr = layout.menu_rect;

        // Soft grounded elevation shadow + frosted dark/light Liquid Glass card
        let sh = (10.0 * dpi).round();
        self.surface.push_rrect(
            mr.x - sh * 0.35,
            mr.y + (4.0 * dpi).round(),
            mr.w + sh * 0.7,
            mr.h + sh * 0.45,
            13.0 * dpi,
            [0.0, 0.0, 0.0, if self.dark_mode { 0.46 } else { 0.22 }],
            0.0,
            0.0,
        );
        let bg = if self.dark_mode {
            [0.11, 0.13, 0.18, 0.94]
        } else {
            [0.98, 0.99, 1.0, 0.95]
        };
        self.surface.push_rrect(
            mr.x,
            mr.y,
            mr.w,
            mr.h,
            11.0 * dpi,
            bg,
            1.0,
            if self.dark_mode { 0.20 } else { 0.16 },
        );

        for &sep_y in &layout.separators {
            self.surface.push_rrect(
                mr.x + (12.0 * dpi).round(),
                sep_y,
                mr.w - (24.0 * dpi).round(),
                1.0,
                0.0,
                self.surface_fill(0.12),
                0.0,
                0.0,
            );
        }

        let ink = self.ink();
        let muted = self.muted();
        let font_sm = (12.0 * dpi).round() as u32;
        let font_xs = (10.5 * dpi).round() as u32;
        let ico_px = (12.5 * dpi).round() as u32;

        for (idx, r_m) in layout.item_rects {
            let Some(item) = items.get(idx) else {
                continue;
            };
            let r = RectF {
                x: r_m.x,
                y: r_m.y,
                w: r_m.w,
                h: r_m.h,
            };
            let hit_id = HitId::CtxAction(item.cmd);
            let hov = item.enabled && self.hover_hit == Some(hit_id);
            if hov {
                let hbg = if item.danger {
                    [0.86, 0.24, 0.28, 0.85]
                } else {
                    [0.18, 0.56, 0.98, 0.82]
                };
                self.surface.push_rrect(r.x, r.y, r.w, r.h, 7.0 * dpi, hbg, 0.0, 0.0);
            }
            let col = if !item.enabled {
                muted
            } else if hov {
                [255, 255, 255]
            } else if item.danger {
                [255, 118, 118]
            } else {
                ink
            };
            let alpha = if item.enabled { 1.0 } else { 0.38 };
            let ix = r.x + (10.0 * dpi).round();
            let iw = self.draw_icon(
                item.icon,
                ico_px,
                ix,
                r.y + ((r.h - ico_px as f32) * 0.5).round(),
                col,
                alpha,
            );
            if let Some(m) = self.text.get_or_rasterize(item.label, font_sm, 500) {
                self.surface.push_text_ct(
                    &m,
                    ix + iw + (8.0 * dpi).round(),
                    r.y + (r.h - m.h as f32) * 0.5,
                    col,
                    alpha,
                );
            }
            if !item.shortcut.is_empty() {
                if let Some(ms) = self.text.get_or_rasterize(item.shortcut, font_xs, 400) {
                    self.surface.push_text_ct(
                        &ms,
                        r.x + r.w - (10.0 * dpi).round() - ms.w as f32,
                        r.y + (r.h - ms.h as f32) * 0.5,
                        if hov { [240, 246, 255] } else { muted },
                        if item.enabled { 0.78 } else { 0.32 },
                    );
                }
            }
            if item.enabled {
                self.hit_spots.push((hit_id, r));
            }
        }
    }

    fn build_status_left(&self) -> String {
        let tab = self.tab();
        match &tab.location {
            Location::ThisPc => format!("共 {} 个驱动器 · {} 个快速访问", self.drives.len(), self.places.len()),
            Location::RecycleBin => {
                let count = tab.recycle_entries.len();
                if count == 0 {
                    "回收站为空".to_string()
                } else {
                    let total_bytes = if tab.archive_bytes == 0 {
                        tab.recycle_summary.1
                    } else {
                        tab.archive_bytes
                    };
                    let sel_count = tab.selected_names.len();
                    if sel_count == 0 {
                        format!("回收站 · 共 {count} 项 · 总计 {}", format_size(total_bytes))
                    } else {
                        format!(
                            "回收站 · 共 {count} 项 · 总计 {} · 已选 {sel_count} 项",
                            format_size(total_bytes)
                        )
                    }
                }
            }
            Location::Dir(_) => {
                let total = tab.filtered.len();
                let (sel_count, sel_bytes) = tab.selection_totals();
                let watch_tag = if self.watcher.is_some() { " · ● 实时监控" } else { "" };
                if sel_count == 0 {
                    format!("共 {total} 项{watch_tag}")
                } else if sel_bytes > 0 {
                    format!("共 {total} 项 · 已选 {sel_count} 项 ({}){watch_tag}", format_size(sel_bytes))
                } else {
                    format!("共 {total} 项 · 已选 {sel_count} 项{watch_tag}")
                }
            }
            Location::ZipArchive(_) => {
                let total = tab.filtered.len();
                format!("ZIP 压缩包只读预览 · 共 {total} 项 · 解压后约 {}", format_size(tab.archive_bytes))
            }
        }
    }

    fn build_status_right(&self) -> Option<String> {
        if let Location::Dir(ref dir) = self.tab().location {
            let ds = dir.to_string_lossy().to_ascii_uppercase();
            if let Some(drv) = self.drives.iter().find(|d| ds.starts_with(&d.letter.to_ascii_uppercase())) {
                return Some(format!(
                    "{} 可用 / 共 {} ({:.0}% 已用)",
                    format_drive_gb(drv.free_bytes),
                    format_drive_gb(drv.total_bytes),
                    drv.used_pct
                ));
            }
        }
        if let Some(ref clip) = self.clipboard {
            let verb = match clip.mode {
                ClipboardMode::Copy => "已复制",
                ClipboardMode::Cut => "已剪切",
            };
            return Some(format!("{verb} {} 项 (Ctrl+V 粘贴)", clip.paths.len()));
        }
        None
    }

    fn render_sidebar(&mut self, r: RectF) {
        let dpi = self.dpi;
        let ink = self.ink();
        let muted = self.muted();
        let font_hdr = (10.5 * dpi).round() as u32;
        let font_item = (12.0 * dpi).round() as u32;
        let font_sub = (10.0 * dpi).round() as u32;
        let ico_px = (14.0 * dpi).round() as u32;

        self.surface.push_scissor(r.x, r.y, r.w, r.h);

        let mut y = r.y + (10.0 * dpi).round();
        let ix = r.x + (8.0 * dpi).round();
        let iw = r.w - (16.0 * dpi).round();

        self.draw_text("快速访问", font_hdr, 600, (ix + (6.0 * dpi).round(), y), muted, 0.85);
        y += (19.0 * dpi).round();

        let active_loc = self.tab().location.clone();
        let places = self.places.clone();
        let item_h = (28.0 * dpi).round();
        for (idx, p) in places.iter().enumerate() {
            if y + item_h > r.y + r.h - (6.0 * dpi) {
                break;
            }
            let ir = RectF { x: ix, y, w: iw, h: item_h };
            let is_active = matches!(&p.target, QuickTarget::Location(l) if l == &active_loc);
            let is_drop = matches!(self.drag_drop_target, Some(DropTarget::SidebarPlace(di, _)) if di == idx);
            let hov = self.hover_hit == Some(HitId::SidebarPlace(idx));
            if is_drop {
                self.surface
                    .push_rrect(ir.x, ir.y, ir.w, ir.h, 7.0 * dpi, [0.18, 0.64, 1.0, 0.36], 0.0, 0.0);
                let pill_w = (3.0 * dpi).round().max(2.0);
                let pill_h = (ir.h - (8.0 * dpi).round()).max(10.0);
                self.surface.push_rrect(
                    ir.x + 1.0,
                    ir.y + (ir.h - pill_h) * 0.5,
                    pill_w,
                    pill_h,
                    pill_w * 0.5,
                    [0.36, 0.84, 1.0, 1.0],
                    0.0,
                    0.0,
                );
            } else if is_active {
                self.surface
                    .push_rrect(ir.x, ir.y, ir.w, ir.h, 7.0 * dpi, [0.18, 0.56, 0.98, 0.24], 0.0, 0.0);
                let pill_w = (3.0 * dpi).round().max(2.0);
                let pill_h = (ir.h - (10.0 * dpi).round()).max(10.0);
                self.surface.push_rrect(
                    ir.x + 1.0,
                    ir.y + (ir.h - pill_h) * 0.5,
                    pill_w,
                    pill_h,
                    pill_w * 0.5,
                    [0.24, 0.72, 1.0, 1.0],
                    0.0,
                    0.0,
                );
            } else if hov {
                self.surface
                    .push_rrect(ir.x, ir.y, ir.w, ir.h, 7.0 * dpi, self.surface_fill(0.08), 0.0, 0.0);
            }
            self.draw_icon(
                p.icon_glyph,
                ico_px,
                ir.x + (10.0 * dpi).round(),
                ir.y + ((ir.h - ico_px as f32) * 0.5).round(),
                if is_active { [96, 196, 255] } else { p.accent },
                1.0,
            );
            self.draw_text(
                &p.label,
                font_item,
                if is_active { 600 } else { 400 },
                (ir.x + (31.0 * dpi).round(), ir.y + (6.0 * dpi).round()),
                ink,
                1.0,
            );
            self.hit_spots.push((HitId::SidebarPlace(idx), ir));
            y += item_h + (2.0 * dpi).round();
        }

        // Divider + Drives section
        y += (6.0 * dpi).round();
        self.surface
            .push_rrect(ix + (4.0 * dpi), y, iw - (8.0 * dpi), 1.0, 0.0, self.surface_fill(0.11), 0.0, 0.0);
        y += (9.0 * dpi).round();
        self.draw_text("此电脑 · 驱动器", font_hdr, 600, (ix + (6.0 * dpi).round(), y), muted, 0.85);
        y += (19.0 * dpi).round();

        let drives = self.drives.clone();
        let drv_h = (44.0 * dpi).round();
        let drv_ico_sz = (22.0 * dpi).round();
        let drv_fallback_px = (18.0 * dpi).round() as u32;
        for (idx, d) in drives.iter().enumerate() {
            if y + drv_h > r.y + r.h - (6.0 * dpi) {
                break;
            }
            let dr = RectF { x: ix, y, w: iw, h: drv_h };
            let is_active = matches!(&active_loc, Location::Dir(p) if p.to_string_lossy().eq_ignore_ascii_case(&d.root));
            let is_drop = matches!(self.drag_drop_target, Some(DropTarget::SidebarDrive(di, _)) if di == idx);
            let hov = self.hover_hit == Some(HitId::SidebarDrive(idx));
            if is_drop {
                self.surface
                    .push_rrect(dr.x, dr.y, dr.w, dr.h, 7.0 * dpi, [0.18, 0.64, 1.0, 0.36], 0.0, 0.0);
                let pill_w = (3.0 * dpi).round().max(2.0);
                let pill_h = (dr.h - (10.0 * dpi).round()).max(12.0);
                self.surface.push_rrect(
                    dr.x + 1.0,
                    dr.y + (dr.h - pill_h) * 0.5,
                    pill_w,
                    pill_h,
                    pill_w * 0.5,
                    [0.36, 0.84, 1.0, 1.0],
                    0.0,
                    0.0,
                );
            } else if is_active {
                self.surface
                    .push_rrect(dr.x, dr.y, dr.w, dr.h, 7.0 * dpi, [0.18, 0.56, 0.98, 0.24], 0.0, 0.0);
                let pill_w = (3.0 * dpi).round().max(2.0);
                let pill_h = (dr.h - (14.0 * dpi).round()).max(12.0);
                self.surface.push_rrect(
                    dr.x + 1.0,
                    dr.y + (dr.h - pill_h) * 0.5,
                    pill_w,
                    pill_h,
                    pill_w * 0.5,
                    [0.24, 0.72, 1.0, 1.0],
                    0.0,
                    0.0,
                );
            } else if hov {
                self.surface
                    .push_rrect(dr.x, dr.y, dr.w, dr.h, 7.0 * dpi, self.surface_fill(0.08), 0.0, 0.0);
            }
            if let Some((ikey, pm)) = self.shell_icons.get_for_drive(d.kind, &d.root) {
                self.surface.push_pixmap(
                    ikey,
                    &pm,
                    dr.x + (8.0 * dpi).round(),
                    dr.y + ((dr.h - drv_ico_sz) * 0.5).round(),
                    drv_ico_sz,
                    drv_ico_sz,
                    1.0,
                    0.0,
                );
            } else {
                self.draw_icon(
                    d.kind.icon_glyph(),
                    drv_fallback_px,
                    dr.x + (10.0 * dpi).round(),
                    dr.y + ((dr.h - drv_fallback_px as f32) * 0.5).round(),
                    [96, 185, 255],
                    1.0,
                );
            }
            let text_x = dr.x + (35.0 * dpi).round();
            self.draw_text(
                &truncate_str(&d.display_name, 16),
                (11.5 * dpi).round() as u32,
                if is_active { 600 } else { 500 },
                (text_x, dr.y + (5.0 * dpi).round()),
                ink,
                1.0,
            );

            // Compact drive capacity bar
            let bar_x = text_x;
            let bar_y = dr.y + (23.0 * dpi).round();
            let bar_w = (dr.w - (41.0 * dpi).round()).max(20.0);
            let bar_h = (4.0 * dpi).round().max(3.0);
            self.surface
                .push_rrect(bar_x, bar_y, bar_w, bar_h, bar_h * 0.5, self.surface_fill(0.14), 0.0, 0.0);
            let fill_w = (bar_w * (d.used_pct / 100.0)).max(if d.used_pct > 0.0 { 4.0 } else { 0.0 });
            let bar_col = drive_bar_color(d.used_pct);
            if fill_w > 0.5 {
                self.surface
                    .push_rrect(bar_x, bar_y, fill_w, bar_h, bar_h * 0.5, bar_col, 0.0, 0.0);
            }

            let cap_txt = if d.total_bytes > 0 {
                format!("{} 可用 / {}", format_drive_gb(d.free_bytes), format_drive_gb(d.total_bytes))
            } else {
                "未就绪".to_string()
            };
            self.draw_text(&cap_txt, font_sub, 400, (bar_x, dr.y + (29.0 * dpi).round()), muted, 0.9);
            self.hit_spots.push((HitId::SidebarDrive(idx), dr));
            y += drv_h + (4.0 * dpi).round();
        }

        self.surface.pop_scissor();
    }

    fn render_this_pc(&mut self, body: RectF) {
        let dpi = self.dpi;
        let ink = self.ink();
        let muted = self.muted();
        let pad = (16.0 * dpi).round();
        let gap = (12.0 * dpi).round();
        let font_sec = (13.0 * dpi).round() as u32;
        let font_title = (12.5 * dpi).round() as u32;
        let font_sub = (11.0 * dpi).round() as u32;
        let ico_big = (24.0 * dpi).round() as u32;

        self.list_rect = RectF::default();
        self.surface.push_scissor(body.x, body.y, body.w, body.h);

        let mut y = body.y + pad;
        self.draw_text("设备和驱动器", font_sec, 600, (body.x + pad, y), ink, 1.0);
        y += (26.0 * dpi).round();

        let inner_w = body.w - pad * 2.0;
        let cols = if inner_w >= 680.0 * dpi {
            3
        } else if inner_w >= 420.0 * dpi {
            2
        } else {
            1
        };
        let card_w = ((inner_w - gap * (cols as f32 - 1.0)) / cols as f32).floor();
        let card_h = (88.0 * dpi).round();
        let drives = self.drives.clone();

        for (i, d) in drives.iter().enumerate() {
            let col = i % cols;
            let row = i / cols;
            let cx = body.x + pad + col as f32 * (card_w + gap);
            let cy = y + row as f32 * (card_h + gap);
            let cr = RectF { x: cx, y: cy, w: card_w, h: card_h };
            let hov = self.hover_hit == Some(HitId::DriveCard(i));
            self.surface.push_rrect(
                cr.x,
                cr.y,
                cr.w,
                cr.h,
                10.0 * dpi,
                self.surface_fill(if hov { 0.12 } else { 0.05 }),
                0.0,
                0.0,
            );

            let drv_ico_sz = (24.0 * dpi).round();
            if let Some((ikey, pm)) = self.shell_icons.get_for_drive(d.kind, &d.root) {
                self.surface.push_pixmap(
                    ikey,
                    &pm,
                    cr.x + (14.0 * dpi).round(),
                    cr.y + (16.0 * dpi).round(),
                    drv_ico_sz,
                    drv_ico_sz,
                    1.0,
                    0.0,
                );
            } else {
                self.draw_icon(
                    d.kind.icon_glyph(),
                    ico_big,
                    cr.x + (14.0 * dpi).round(),
                    cr.y + (16.0 * dpi).round(),
                    [96, 185, 255],
                    1.0,
                );
            }
            let tx = cr.x + (48.0 * dpi).round();
            let title = if d.fs_name.is_empty() {
                d.display_name.clone()
            } else {
                format!("{} · {}", d.display_name, d.fs_name)
            };
            self.draw_text(&truncate_str(&title, 26), font_title, 600, (tx, cr.y + (14.0 * dpi).round()), ink, 1.0);

            let bar_w = (cr.w - (62.0 * dpi).round()).max(40.0);
            let bar_y = cr.y + (40.0 * dpi).round();
            let bar_h = (7.0 * dpi).round();
            self.surface
                .push_rrect(tx, bar_y, bar_w, bar_h, bar_h * 0.5, self.surface_fill(0.14), 0.0, 0.0);
            let fill_w = (bar_w * (d.used_pct / 100.0)).max(if d.used_pct > 0.0 { 6.0 } else { 0.0 });
            if fill_w > 0.5 {
                self.surface
                    .push_rrect(tx, bar_y, fill_w, bar_h, bar_h * 0.5, drive_bar_color(d.used_pct), 0.0, 0.0);
            }

            let cap = if d.total_bytes > 0 {
                format!(
                    "{} 可用，共 {} ({:.0}%)",
                    format_drive_gb(d.free_bytes),
                    format_drive_gb(d.total_bytes),
                    d.used_pct
                )
            } else {
                "驱动器未就绪".to_string()
            };
            self.draw_text(&cap, font_sub, 400, (tx, cr.y + (56.0 * dpi).round()), muted, 0.92);
            self.hit_spots.push((HitId::DriveCard(i), cr));
        }

        let drv_rows = drives.len().div_ceil(cols).max(1);
        y += drv_rows as f32 * (card_h + gap) + (12.0 * dpi).round();

        // Quick folders section
        if y + (80.0 * dpi) < body.y + body.h {
            self.draw_text("常用文件夹", font_sec, 600, (body.x + pad, y), ink, 1.0);
            y += (26.0 * dpi).round();

            let q_cols = if inner_w >= 620.0 * dpi { 4 } else { 3 };
            let q_w = ((inner_w - gap * (q_cols as f32 - 1.0)) / q_cols as f32).floor();
            let q_h = (56.0 * dpi).round();
            let places = self.places.clone();
            let mut qi = 0usize;
            for (orig_idx, p) in places.iter().enumerate() {
                if matches!(p.target, QuickTarget::Location(Location::ThisPc)) {
                    continue;
                }
                let col = qi % q_cols;
                let row = qi / q_cols;
                let qx = body.x + pad + col as f32 * (q_w + gap);
                let qy = y + row as f32 * (q_h + gap);
                if qy + q_h > body.y + body.h - (6.0 * dpi) {
                    break;
                }
                let qr = RectF { x: qx, y: qy, w: q_w, h: q_h };
                let hov = self.hover_hit == Some(HitId::QuickCard(orig_idx));
                self.surface.push_rrect(
                    qr.x,
                    qr.y,
                    qr.w,
                    qr.h,
                    10.0 * dpi,
                    self.surface_fill(if hov { 0.12 } else { 0.05 }),
                    0.0,
                    0.0,
                );
                let q_ico_sz = (20.0 * dpi).round();
                let drew_shell = if matches!(p.target, QuickTarget::Location(Location::Dir(_))) {
                    if let Some((ikey, pm)) = self.shell_icons.get_for_folder() {
                        self.surface.push_pixmap(
                            ikey,
                            &pm,
                            qr.x + (14.0 * dpi).round(),
                            qr.y + ((qr.h - q_ico_sz) * 0.5).round(),
                            q_ico_sz,
                            q_ico_sz,
                            1.0,
                            0.0,
                        );
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if !drew_shell {
                    self.draw_icon(
                        p.icon_glyph,
                        (19.0 * dpi).round() as u32,
                        qr.x + (14.0 * dpi).round(),
                        qr.y + (18.0 * dpi).round(),
                        p.accent,
                        1.0,
                    );
                }
                self.draw_text(
                    &p.label,
                    font_title,
                    500,
                    (qr.x + (42.0 * dpi).round(), qr.y + (19.0 * dpi).round()),
                    ink,
                    1.0,
                );
                self.hit_spots.push((HitId::QuickCard(orig_idx), qr));
                qi += 1;
            }
        }

        self.surface.pop_scissor();
    }

    fn schedule_icon_hydration(&mut self) {
        if !self.pending_icon_hydrate && !self.smoke_only {
            self.pending_icon_hydrate = unsafe {
                PostMessageW(self.hwnd, WM_ICON_HYDRATE, WPARAM(0), LPARAM(0)).is_ok()
            };
        }
    }

    fn render_file_list(&mut self, body: RectF) {
        let dpi = self.dpi;
        let hdr_h = (30.0 * dpi).round();
        let row_h = self.row_height_px();
        let sb_w = (10.0 * dpi).round();
        let inner_w = (body.w - sb_w - (8.0 * dpi).round()).max(160.0);
        let ink = self.ink();
        let muted = self.muted();
        let font_hdr = (11.5 * dpi).round() as u32;
        let font_row = match self.density {
            ViewDensity::Comfortable | ViewDensity::Grid => (12.0 * dpi).round() as u32,
            ViewDensity::Compact => (11.2 * dpi).round() as u32,
        };
        let ico_px = match self.density {
            ViewDensity::Comfortable | ViewDensity::Grid => (15.0 * dpi).round() as u32,
            ViewDensity::Compact => (13.0 * dpi).round() as u32,
        };

        let in_recycle = matches!(self.tab().location, Location::RecycleBin);
        let cols = if in_recycle {
            [
                (SortKey::Name, "名称", 0.36, false),
                (SortKey::Modified, "删除日期", 0.20, false),
                (SortKey::Type, "原位置", 0.32, false),
                (SortKey::Size, "大小", 0.12, true),
            ]
        } else {
            [
                (SortKey::Name, "名称", 0.48, false),
                (SortKey::Modified, "修改日期", 0.21, false),
                (SortKey::Type, "类型", 0.19, false),
                (SortKey::Size, "大小", 0.12, true),
            ]
        };

        // Borderless column header strip + 1px bottom hairline
        let sort_key = self.tab().sort_key;
        let sort_desc = self.tab().sort_desc;
        let mut cx = body.x + (6.0 * dpi).round();
        for (key, label, frac, align_r) in cols {
            let cw = (inner_w * frac).floor();
            let hr = RectF { x: cx, y: body.y, w: cw, h: hdr_h };
            if self.hover_hit == Some(HitId::Sort(key)) {
                self.surface.push_rrect(
                    hr.x + 2.0,
                    hr.y + 4.0,
                    hr.w - 4.0,
                    hr.h - 8.0,
                    5.0 * dpi,
                    self.surface_fill(0.08),
                    0.0,
                    0.0,
                );
            }
            let txt = if sort_key == key {
                format!("{label} {}", if sort_desc { "▼" } else { "▲" })
            } else {
                label.to_string()
            };
            let hcol = if sort_key == key { ink } else { muted };
            if align_r {
                self.draw_text_right(
                    &txt,
                    font_hdr,
                    600,
                    (hr.x + hr.w - (8.0 * dpi).round(), hr.y + (7.0 * dpi).round()),
                    hcol,
                    1.0,
                );
            } else {
                self.draw_text(&txt, font_hdr, 600, (hr.x + (4.0 * dpi).round(), hr.y + (7.0 * dpi).round()), hcol, 1.0);
            }
            self.hit_spots.push((HitId::Sort(key), hr));
            cx += cw;
        }
        self.surface
            .push_rrect(body.x, body.y + hdr_h, body.w, 1.0, 0.0, self.surface_fill(0.10), 0.0, 0.0);

        let list_r = RectF {
            x: body.x,
            y: body.y + hdr_h + 2.0,
            w: body.w,
            h: (body.h - hdr_h - 2.0).max(1.0),
        };
        self.list_rect = list_r;

        if let Some(err) = self.tab().load_error.clone() {
            self.draw_text(
                &err,
                (13.0 * dpi).round() as u32,
                500,
                (list_r.x + (20.0 * dpi).round(), list_r.y + (24.0 * dpi).round()),
                [248, 128, 128],
                1.0,
            );
            return;
        }

        let total_rows = self.tab().filtered.len();
        if total_rows == 0 {
            let empty_txt = if self.tab().loading {
                "正在加载..."
            } else if self.tab().search.is_empty() {
                if in_recycle {
                    "回收站为空"
                } else {
                    "此文件夹为空"
                }
            } else {
                "没有匹配筛选条件的文件"
            };
            self.draw_text(
                empty_txt,
                (13.0 * dpi).round() as u32,
                400,
                (list_r.x + (20.0 * dpi).round(), list_r.y + (24.0 * dpi).round()),
                muted,
                0.85,
            );
            return;
        }

        self.viewport.row_height = row_h;
        self.viewport.viewport_height = list_r.h;
        self.viewport.total_rows = total_rows;
        self.viewport.set_scroll(self.tab().scroll_y);
        self.tab_mut().scroll_y = self.viewport.scroll_y;

        let vis = self.viewport.visible_rows();
        let rename_target = match &self.focus {
            InputFocus::Rename { old_path, input } => Some((old_path.clone(), input.display_with_caret(42))),
            _ => None,
        };

        self.surface.push_scissor(list_r.x, list_r.y, list_r.w, list_r.h);
        let mut icon_budget = MAX_ICON_EXTRACTIONS_PER_FRAME;
        let mut deferred_icons = false;
        for row_idx in vis.first..vis.end {
            let Some(entry) = self
                .tab()
                .filtered
                .get(row_idx)
                .and_then(|&eidx| self.tab().entries.get(eidx))
                .cloned()
            else {
                continue;
            };
            let selected = self.tab().is_selected(&entry);
            let is_drop = matches!(self.drag_drop_target, Some(DropTarget::Row(di, _)) if di == row_idx);
            let hovered = self.hover_row == Some(row_idx);
            let ry = list_r.y + self.viewport.row_y(row_idx);

            let row_bg = if is_drop {
                [0.18, 0.64, 1.0, 0.36]
            } else if selected {
                [0.18, 0.56, 0.98, 0.30]
            } else if hovered {
                self.surface_fill(0.08)
            } else {
                [0.0, 0.0, 0.0, 0.0]
            };
            if row_bg[3] > 0.001 {
                self.surface.push_rrect(
                    list_r.x + (2.0 * dpi).round(),
                    ry + 1.0,
                    inner_w,
                    row_h - 2.0,
                    6.0 * dpi,
                    row_bg,
                    0.0,
                    0.0,
                );
                if is_drop {
                    let pill_w = (3.0 * dpi).round().max(2.0);
                    self.surface.push_rrect(
                        list_r.x + (3.0 * dpi).round(),
                        ry + (4.0 * dpi).round(),
                        pill_w,
                        (row_h - (8.0 * dpi).round()).max(8.0),
                        pill_w * 0.5,
                        [0.36, 0.84, 1.0, 1.0],
                        0.0,
                        0.0,
                    );
                }
            }

            let mut rx = body.x + (6.0 * dpi).round();
            let ty = ry + ((row_h - (15.0 * dpi)) * 0.5).round();
            let ico_sz = match self.density {
                ViewDensity::Comfortable | ViewDensity::Grid => (16.0 * dpi).round(),
                ViewDensity::Compact => (14.0 * dpi).round(),
            };
            let iy = ry + ((row_h - ico_sz) * 0.5).round();
            let alpha = if entry.is_hidden { 0.62 } else { 1.0 };

            // Col 0: Real Windows Shell Icon (budgeted per frame with instant Fluent fallback) + Name
            let w0 = (inner_w * cols[0].2).floor();
            let (icon_opt, was_deferred) =
                self.shell_icons
                    .get_for_entry_budgeted(entry.is_dir, &entry.path, &mut icon_budget);
            if was_deferred {
                deferred_icons = true;
            }
            if let Some((ikey, pm)) = icon_opt {
                self.surface
                    .push_pixmap(ikey, &pm, rx + (4.0 * dpi).round(), iy, ico_sz, ico_sz, alpha, 0.0);
            } else {
                self.draw_icon(
                    entry.icon_glyph,
                    ico_px,
                    rx + (4.0 * dpi).round(),
                    ry + ((row_h - ico_px as f32) * 0.5).round(),
                    entry.icon_accent,
                    alpha,
                );
            }
            let name_x = rx + ico_sz + (10.0 * dpi).round();
            let is_renaming = rename_target
                .as_ref()
                .is_some_and(|(p, _)| p == &entry.path);
            if let Some((_, ref rbuf)) = rename_target.as_ref().filter(|_| is_renaming) {
                let ren_w = (w0 - (30.0 * dpi)).max(80.0);
                self.surface.push_rrect(
                    name_x - (4.0 * dpi),
                    ry + (3.0 * dpi),
                    ren_w,
                    row_h - (6.0 * dpi),
                    4.0 * dpi,
                    [0.18, 0.56, 0.98, 0.28],
                    0.0,
                    0.0,
                );
                self.surface.push_rrect(
                    name_x - (4.0 * dpi),
                    ry + row_h - (4.0 * dpi),
                    ren_w,
                    1.5,
                    0.0,
                    [0.24, 0.72, 1.0, 0.95],
                    0.0,
                    0.0,
                );
                self.draw_text(rbuf, font_row, 600, (name_x, ty), [255, 255, 255], 1.0);
            } else {
                let max_c = ((w0 - 34.0 * dpi) / (7.2 * dpi)).max(10.0) as usize;
                let name_txt = truncate_str(&entry.name, max_c);
                self.draw_text(
                    &name_txt,
                    font_row,
                    if selected { 600 } else { 400 },
                    (name_x, ty),
                    ink,
                    alpha,
                );
            }
            rx += w0;

            // Col 1: Modified date
            let w1 = (inner_w * cols[1].2).floor();
            self.draw_text(&entry.modified_str, font_row, 400, (rx + (4.0 * dpi).round(), ty), muted, alpha);
            rx += w1;

            // Col 2: Type label
            let w2 = (inner_w * cols[2].2).floor();
            let max_tc = ((w2 - 10.0 * dpi) / (7.5 * dpi)).max(6.0) as usize;
            self.draw_text(
                &truncate_str(&entry.type_label, max_tc),
                font_row,
                400,
                (rx + (4.0 * dpi).round(), ty),
                muted,
                alpha,
            );
            rx += w2;

            // Col 3: Size
            let w3 = (inner_w * cols[3].2).floor();
            let size_txt = if entry.is_dir {
                "--".to_string()
            } else {
                format_size(entry.size)
            };
            self.draw_text_right(
                &size_txt,
                font_row,
                400,
                (rx + w3 - (8.0 * dpi).round(), ty),
                if entry.is_dir { muted } else { ink },
                alpha,
            );
        }
        self.surface.pop_scissor();

        if deferred_icons {
            self.schedule_icon_hydration();
        }

        // Interactive scrollbar
        let track_pad = (4.0 * dpi).round();
        let track_w = (8.0 * dpi).round();
        let track_r = RectF {
            x: list_r.x + list_r.w - track_w - (3.0 * dpi).round(),
            y: list_r.y + track_pad,
            w: track_w,
            h: (list_r.h - track_pad * 2.0).max(12.0),
        };
        self.scrollbar_track = track_r;
        if let Some((ty, th)) = self.viewport.scrollbar_thumb(track_r.h, 28.0 * dpi) {
            let thumb_r = RectF {
                x: track_r.x + 1.0,
                y: track_r.y + ty,
                w: (track_r.w - 2.0).max(4.0),
                h: th,
            };
            let active = self.dragging_scrollbar.is_some();
            self.surface.push_rrect(
                thumb_r.x,
                thumb_r.y,
                thumb_r.w,
                thumb_r.h,
                thumb_r.w * 0.5,
                self.surface_fill(if active { 0.55 } else { 0.34 }),
                0.0,
                0.0,
            );
            self.scrollbar_thumb = Some(thumb_r);
        }
    }

    fn render_file_grid(&mut self, body: RectF) {
        let dpi = self.dpi;
        let hdr_h = (30.0 * dpi).round();
        let sb_w = (10.0 * dpi).round();
        let inner_w = (body.w - sb_w - (6.0 * dpi).round()).max(140.0);
        let ink = self.ink();
        let muted = self.muted();
        let font_hdr = (11.5 * dpi).round() as u32;
        let font_lbl = (11.0 * dpi).round() as u32;

        let in_dir = matches!(self.tab().location, Location::Dir(_));
        let in_recycle = matches!(self.tab().location, Location::RecycleBin);
        let sort_cols = if in_recycle {
            [
                (SortKey::Name, "名称"),
                (SortKey::Modified, "删除日期"),
                (SortKey::Type, "原位置"),
                (SortKey::Size, "大小"),
            ]
        } else {
            [
                (SortKey::Name, "名称"),
                (SortKey::Modified, "修改日期"),
                (SortKey::Type, "类型"),
                (SortKey::Size, "大小"),
            ]
        };

        // Compact borderless sort bar at top + 1px hairline
        let sort_key = self.tab().sort_key;
        let sort_desc = self.tab().sort_desc;
        let mut sx = body.x + (8.0 * dpi).round();
        self.draw_text("排序:", font_hdr, 500, (sx, body.y + (7.0 * dpi).round()), muted, 0.78);
        sx += (36.0 * dpi).round();
        for (key, label) in sort_cols {
            let txt = if sort_key == key {
                format!("{label} {}", if sort_desc { "▼" } else { "▲" })
            } else {
                label.to_string()
            };
            let tw = self
                .text
                .get_or_rasterize(&txt, font_hdr, 600)
                .map(|m| m.w as f32)
                .unwrap_or(48.0 * dpi);
            let hr = RectF {
                x: sx,
                y: body.y + (3.0 * dpi).round(),
                w: tw + (14.0 * dpi).round(),
                h: hdr_h - (6.0 * dpi).round(),
            };
            let hov = self.hover_hit == Some(HitId::Sort(key));
            if hov {
                self.surface
                    .push_rrect(hr.x, hr.y, hr.w, hr.h, 5.0 * dpi, self.surface_fill(0.09), 0.0, 0.0);
            }
            self.draw_text(
                &txt,
                font_hdr,
                if sort_key == key { 600 } else { 500 },
                (hr.x + (7.0 * dpi).round(), body.y + (7.0 * dpi).round()),
                if sort_key == key { ink } else { muted },
                1.0,
            );
            self.hit_spots.push((HitId::Sort(key), hr));
            sx += hr.w + (4.0 * dpi).round();
        }
        self.surface
            .push_rrect(body.x, body.y + hdr_h, body.w, 1.0, 0.0, self.surface_fill(0.10), 0.0, 0.0);

        let top_pad = (6.0 * dpi).round();
        let list_r = RectF {
            x: body.x,
            y: body.y + hdr_h + top_pad,
            w: body.w,
            h: (body.h - hdr_h - top_pad).max(1.0),
        };
        self.list_rect = list_r;

        if let Some(err) = self.tab().load_error.clone() {
            self.grid_metrics = compute_grid_metrics(inner_w, dpi, 0);
            self.draw_text(
                &err,
                (13.0 * dpi).round() as u32,
                500,
                (list_r.x + (20.0 * dpi).round(), list_r.y + (20.0 * dpi).round()),
                [248, 128, 128],
                1.0,
            );
            return;
        }

        let total_items = self.tab().filtered.len();
        let metrics = compute_grid_metrics(inner_w, dpi, total_items);
        self.grid_metrics = metrics;

        if total_items == 0 {
            let empty_txt = if self.tab().loading {
                "正在加载..."
            } else if self.tab().search.is_empty() {
                if in_recycle {
                    "回收站为空"
                } else {
                    "此文件夹为空"
                }
            } else {
                "没有匹配筛选条件的文件"
            };
            self.draw_text(
                empty_txt,
                (13.0 * dpi).round() as u32,
                400,
                (list_r.x + (20.0 * dpi).round(), list_r.y + (20.0 * dpi).round()),
                muted,
                0.85,
            );
            return;
        }

        self.viewport.row_height = metrics.row_stride;
        self.viewport.viewport_height = list_r.h;
        self.viewport.total_rows = metrics.total_rows;
        self.viewport.set_scroll(self.tab().scroll_y);
        self.tab_mut().scroll_y = self.viewport.scroll_y;

        // Only the current viewport should spend the synchronous decode budget.
        let vis = VirtualViewport { overscan_rows: 0, ..self.viewport }.visible_rows();
        // Reserve for a partially scrolled row too so scrolling keeps the same decode size.
        let rows = (list_r.h / metrics.row_stride).ceil() as usize + 1;
        self.shell_icons.begin_grid(total_items.min(rows * metrics.cols));
        let rename_target = match &self.focus {
            InputFocus::Rename { old_path, input } => Some((old_path.clone(), input.clone())),
            _ => None,
        };

        let thumb_box = (64.0 * dpi).round();
        let shell_ico_sz = (44.0 * dpi).round();
        let fallback_ico_px = (32.0 * dpi).round() as u32;
        let max_line_chars = ((metrics.cell_w - (12.0 * dpi)) / (6.8 * dpi)).max(8.0) as usize;

        self.surface.push_scissor(list_r.x, list_r.y, list_r.w, list_r.h);
        let mut icon_budget = MAX_ICON_EXTRACTIONS_PER_FRAME;
        let mut thumb_budget = MAX_THUMB_DECODES_PER_FRAME;
        let mut deferred = false;

        for grow in vis.first..vis.end {
            for col in 0..metrics.cols {
                let item_idx = grow * metrics.cols + col;
                let Some(&eidx) = self.tab().filtered.get(item_idx) else {
                    break;
                };
                let Some(entry) = self.tab().entries.get(eidx).cloned() else {
                    continue;
                };
                let selected = self.tab().is_selected(&entry);
                let is_drop = matches!(self.drag_drop_target, Some(DropTarget::Row(di, _)) if di == item_idx);
                let hovered = self.hover_row == Some(item_idx);
                let card = metrics.item_rect(list_r.x, list_r.y, self.viewport.scroll_y, item_idx);
                let alpha = if entry.is_hidden { 0.62 } else { 1.0 };

                // Liquid Glass tile surface
                let tile_bg = if is_drop {
                    [0.18, 0.64, 1.0, 0.36]
                } else if selected {
                    [0.18, 0.56, 0.98, 0.30]
                } else if hovered {
                    self.surface_fill(0.10)
                } else {
                    self.surface_fill(0.035)
                };
                self.surface
                    .push_rrect(card.x, card.y, card.w, card.h, 10.0 * dpi, tile_bg, 0.0, 0.0);
                if is_drop || selected {
                    let bar_col = if is_drop {
                        [0.36, 0.84, 1.0, 0.98]
                    } else {
                        [0.24, 0.72, 1.0, 0.92]
                    };
                    let bar_w = (card.w - (24.0 * dpi).round()).max(20.0);
                    self.surface.push_rrect(
                        card.x + (card.w - bar_w) * 0.5,
                        card.y + card.h - (3.0 * dpi).round().max(2.0),
                        bar_w,
                        (2.0 * dpi).round().max(2.0),
                        1.0,
                        bar_col,
                        0.0,
                        0.0,
                    );
                }

                // Centered 64dp thumbnail or large Shell icon
                let box_x = card.x + ((card.w - thumb_box) * 0.5).round();
                let box_y = card.y + (8.0 * dpi).round();

                let mut drew_visual = false;
                if in_dir && !entry.is_dir && is_supported_thumbnail_ext(&entry.path) {
                    let (thumb_opt, was_def) = self.shell_icons.get_thumbnail_budgeted(
                        &entry.path,
                        entry.modified_filetime,
                        entry.size,
                        &mut thumb_budget,
                    );
                    if was_def {
                        deferred = true;
                    }
                    if let Some((tkey, pm)) = thumb_opt {
                        let pw = pm.width() as f32;
                        let ph = pm.height() as f32;
                        if pw > 0.0 && ph > 0.0 {
                            let scale = (thumb_box / pw).min(thumb_box / ph);
                            let dw = (pw * scale).round().max(1.0);
                            let dh = (ph * scale).round().max(1.0);
                            let dx = box_x + ((thumb_box - dw) * 0.5).round();
                            let dy = box_y + ((thumb_box - dh) * 0.5).round();
                            // Subtle framing backdrop behind transparent images
                            self.surface.push_rrect(
                                dx - 1.0,
                                dy - 1.0,
                                dw + 2.0,
                                dh + 2.0,
                                5.0 * dpi,
                                self.surface_fill(0.06),
                                0.0,
                                0.0,
                            );
                            self.surface.push_pixmap(tkey, &pm, dx, dy, dw, dh, alpha, 0.0);
                            drew_visual = true;
                        }
                    }
                }

                if !drew_visual {
                    let (ico_opt, was_def) = self.shell_icons.get_for_entry_large_budgeted(
                        entry.is_dir,
                        &entry.path,
                        &mut icon_budget,
                    );
                    if was_def {
                        deferred = true;
                    }
                    if let Some((ikey, pm)) = ico_opt {
                        let ix = box_x + ((thumb_box - shell_ico_sz) * 0.5).round();
                        let iy = box_y + ((thumb_box - shell_ico_sz) * 0.5).round();
                        self.surface
                            .push_pixmap(ikey, &pm, ix, iy, shell_ico_sz, shell_ico_sz, alpha, 0.0);
                    } else {
                        let icon_rect = RectF {
                            x: box_x,
                            y: box_y,
                            w: thumb_box,
                            h: thumb_box,
                        };
                        self.draw_icon_centered(
                            entry.icon_glyph,
                            fallback_ico_px,
                            icon_rect,
                            entry.icon_accent,
                            alpha,
                        );
                    }
                }

                // 2-line centered filename or inline rename field
                let lbl_y = box_y + thumb_box + (5.0 * dpi).round();
                let is_renaming = rename_target
                    .as_ref()
                    .is_some_and(|(p, _)| p == &entry.path);
                if let Some((_, ref rbuf)) = rename_target.as_ref().filter(|_| is_renaming) {
                    let rx = card.x + (5.0 * dpi).round();
                    let rw = (card.w - (10.0 * dpi).round()).max(40.0);
                    let rh = (22.0 * dpi).round();
                    self.surface
                        .push_rrect(rx, lbl_y, rw, rh, 4.0 * dpi, [0.18, 0.56, 0.98, 0.32], 0.0, 0.0);
                    self.surface.push_rrect(
                        rx,
                        lbl_y + rh - 1.5,
                        rw,
                        1.5,
                        0.0,
                        [0.24, 0.72, 1.0, 0.95],
                        0.0,
                        0.0,
                    );
                    let disp = rbuf.display_with_caret(max_line_chars);
                    if let Some(m) = self.text.get_or_rasterize(&disp, font_lbl, 600) {
                        self.surface.push_text_ct(
                            &m,
                            rx + (4.0 * dpi).round(),
                            lbl_y + (rh - m.h as f32) * 0.5,
                            [255, 255, 255],
                            1.0,
                        );
                    }
                } else {
                    let weight = if selected { 600 } else { 400 };
                    let (line1, line2) = wrap_filename_two_lines(&entry.name, max_line_chars);
                    let line_h = (15.0 * dpi).round();
                    if let Some(m1) = self.text.get_or_rasterize(&line1, font_lbl, weight) {
                        let tx1 = (card.x + (card.w - m1.w as f32) * 0.5).max(card.x + (4.0 * dpi));
                        self.surface.push_text_ct(&m1, tx1, lbl_y, ink, alpha);
                    }
                    if let Some(ref l2) = line2 {
                        if let Some(m2) = self.text.get_or_rasterize(l2, font_lbl, weight) {
                            let tx2 = (card.x + (card.w - m2.w as f32) * 0.5).max(card.x + (4.0 * dpi));
                            self.surface.push_text_ct(&m2, tx2, lbl_y + line_h, ink, alpha);
                        }
                    }
                }
            }
        }
        self.surface.pop_scissor();

        if deferred {
            self.schedule_icon_hydration();
        }

        // Interactive scrollbar
        let track_pad = (4.0 * dpi).round();
        let track_w = (8.0 * dpi).round();
        let track_r = RectF {
            x: list_r.x + list_r.w - track_w - (3.0 * dpi).round(),
            y: list_r.y + track_pad,
            w: track_w,
            h: (list_r.h - track_pad * 2.0).max(12.0),
        };
        self.scrollbar_track = track_r;
        if let Some((ty, th)) = self.viewport.scrollbar_thumb(track_r.h, 28.0 * dpi) {
            let thumb_r = RectF {
                x: track_r.x + 1.0,
                y: track_r.y + ty,
                w: (track_r.w - 2.0).max(4.0),
                h: th,
            };
            let active = self.dragging_scrollbar.is_some();
            self.surface.push_rrect(
                thumb_r.x,
                thumb_r.y,
                thumb_r.w,
                thumb_r.h,
                thumb_r.w * 0.5,
                self.surface_fill(if active { 0.55 } else { 0.34 }),
                0.0,
                0.0,
            );
            self.scrollbar_thumb = Some(thumb_r);
        }
    }

    fn activate_entry(&mut self, entry: &FsEntry) {
        if matches!(self.tab().location, Location::RecycleBin) {
            self.set_status("回收站项目需先还原后再打开");
            return;
        }
        if entry.is_dir {
            if matches!(self.tab().location, Location::Dir(_)) {
                self.navigate_current(Location::Dir(entry.path.clone()));
            }
        } else if matches!(self.tab().location, Location::ZipArchive(_)) {
            if open_with_shell(&entry.path) {
                self.set_status("已用系统默认程序打开压缩包");
            }
        } else if is_zip_path(&entry.path) {
            self.navigate_current(Location::ZipArchive(entry.path.clone()));
        } else if open_with_shell(&entry.path) {
            self.set_status(format!("正在打开 {}", entry.name));
        } else {
            self.set_status(format!("无法打开 {}", entry.name));
        }
    }

    fn begin_rename(&mut self) {
        if !matches!(self.tab().location, Location::Dir(_)) {
            return;
        }
        let target = self
            .tab()
            .selected_entries()
            .first()
            .map(|e| (e.path.clone(), e.name.clone(), e.is_dir));
        if let Some((path, name, is_dir)) = target {
            self.utf16_decoder.reset();
            self.focus = InputFocus::Rename {
                old_path: path,
                input: TextInputState::new_rename(name, is_dir, RENAME_MAX_CHARS),
            };
        } else {
            self.set_status("请先选中一个文件或文件夹");
        }
    }

    fn commit_rename(&mut self) {
        let InputFocus::Rename { old_path, input } = std::mem::replace(&mut self.focus, InputFocus::None) else {
            return;
        };
        self.utf16_decoder.reset();
        match rename_item(&old_path, &input.buf) {
            Ok(new_path) => {
                let new_name = new_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string();
                if !new_name.is_empty() {
                    self.tab_mut().pending_select_name = Some(new_name.clone());
                }
                self.refresh_current();
                self.set_status(format!("已重命名为 {new_name}"));
            }
            Err(e) => self.set_status(e),
        }
    }

    fn action_new_folder(&mut self) {
        let Location::Dir(dir) = self.tab().location.clone() else {
            return;
        };
        match create_new_folder(&dir) {
            Ok(created) => {
                let name = created
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("新建文件夹")
                    .to_string();
                self.tab_mut().pending_select_name = Some(name.clone());
                self.refresh_current();
                self.utf16_decoder.reset();
                self.focus = InputFocus::Rename {
                    old_path: created,
                    input: TextInputState::new_rename(name, true, RENAME_MAX_CHARS),
                };
                self.set_status("已创建新文件夹（可直接输入名称并按 Enter）");
            }
            Err(e) => self.set_status(e),
        }
    }

    fn action_copy(&mut self, mode: ClipboardMode) {
        if !matches!(self.tab().location, Location::Dir(_)) {
            return;
        }
        let paths: Vec<PathBuf> = self.tab().selected_entries().into_iter().map(|e| e.path.clone()).collect();
        if paths.is_empty() {
            self.set_status("请先选中要操作的文件");
            return;
        }
        let n = paths.len();
        let sys_ok = self.set_file_clipboard(FileClipboard { mode, paths });
        let verb = match mode {
            ClipboardMode::Copy => "已复制",
            ClipboardMode::Cut => "已剪切",
        };
        if sys_ok {
            self.set_status(format!("{verb} {n} 项（已同步系统剪贴板）"));
        } else {
            self.set_status(format!("{verb} {n} 项"));
        }
    }

    fn set_file_clipboard(&mut self, clip: FileClipboard) -> bool {
        let synced = write_system_clipboard_files(self.hwnd, clip.mode, &clip.paths);
        self.clipboard = Some(clip);
        self.clipboard_seq = synced.then(clipboard_sequence_number);
        synced
    }

    fn action_paste(&mut self) {
        let Location::Dir(dest) = self.tab().location.clone() else {
            return;
        };
        // Always check fresh external/system CF_HDROP clipboard first; only fall back to
        // internal clipboard if it has not been superseded by an external clipboard write.
        let before = clipboard_sequence_number();
        let from_system = read_system_clipboard_files(self.hwnd);
        let used_system = from_system.is_some();
        let clip = if let Some(sys_clip) = from_system {
            Some(sys_clip)
        } else if self.has_fresh_internal_clipboard() {
            self.clipboard.clone()
        } else {
            self.clipboard = None;
            self.clipboard_seq = None;
            None
        };
        let Some(clip) = clip else {
            self.set_status("剪贴板为空");
            return;
        };
        self.enqueue_shell_op(PendingShellOp::Paste {
            clip,
            dest,
            before_seq: before,
            used_system,
        });
    }

    fn action_delete(&mut self, permanent: bool) {
        if !matches!(self.tab().location, Location::Dir(_)) {
            return;
        }
        let paths: Vec<PathBuf> = self.tab().selected_entries().into_iter().map(|e| e.path.clone()).collect();
        if paths.is_empty() {
            self.set_status("请先选中要删除的项目");
            return;
        }
        self.enqueue_shell_op(PendingShellOp::Delete {
            paths,
            permanent,
            from_drop_to_recycle: false,
        });
    }

    fn action_recycle_restore_selected(&mut self) {
        self.disarm_confirm();
        let selected = self.tab().selected_recycle_entries();
        if selected.is_empty() {
            self.set_status("请先选中要还原的项目");
            return;
        }
        let mut ok = 0usize;
        let mut fail = 0usize;
        let mut last_dest: Option<PathBuf> = None;
        let mut first_err: Option<String> = None;
        for entry in &selected {
            match restore_entry(entry) {
                Ok(dest) => {
                    ok += 1;
                    last_dest = Some(dest);
                }
                Err(e) => {
                    fail += 1;
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        self.refresh_current();
        if fail == 0 && ok == 1 {
            if let Some(dest) = last_dest {
                self.set_status(format!("已还原至 {}", dest.display()));
            } else {
                self.set_status("已还原 1 项");
            }
        } else if fail == 0 {
            self.set_status(format!("已还原 {ok} 项"));
        } else if ok == 0 {
            self.set_status(first_err.unwrap_or_else(|| "还原失败".to_string()));
        } else {
            self.set_status(format!(
                "已还原 {ok} 项，失败 {fail} 项：{}",
                first_err.unwrap_or_default()
            ));
        }
    }

    fn action_recycle_restore_all(&mut self) {
        self.disarm_confirm();
        let all = self.tab().recycle_entries.clone();
        if all.is_empty() {
            self.set_status("回收站为空");
            return;
        }
        let (ok, fail, first_err) = restore_all(&all);
        self.refresh_current();
        if fail == 0 {
            self.set_status(format!("已全部还原 {ok} 项"));
        } else if ok == 0 {
            self.set_status(first_err.unwrap_or_else(|| "全部还原失败".to_string()));
        } else {
            self.set_status(format!(
                "已还原 {ok} 项，失败 {fail} 项：{}",
                first_err.unwrap_or_default()
            ));
        }
    }

    fn action_recycle_permanent_delete(&mut self) {
        let selected = self.tab().selected_recycle_entries();
        if selected.is_empty() {
            self.disarm_confirm();
            self.set_status("请先选中要永久删除的项目");
            return;
        }
        if !self.is_confirm_armed(DangerConfirmKind::PermanentDelete) {
            self.arm_confirm(DangerConfirmKind::PermanentDelete);
            return;
        }
        self.disarm_confirm();
        let mut ok = 0usize;
        let mut fail = 0usize;
        let mut first_err: Option<String> = None;
        for entry in &selected {
            match permanently_delete_entry(entry) {
                Ok(()) => ok += 1,
                Err(e) => {
                    fail += 1;
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        self.refresh_current();
        if fail == 0 {
            self.set_status(format!("已永久删除 {ok} 项"));
        } else if ok == 0 {
            self.set_status(first_err.unwrap_or_else(|| "永久删除失败".to_string()));
        } else {
            self.set_status(format!(
                "已永久删除 {ok} 项，失败 {fail} 项：{}",
                first_err.unwrap_or_default()
            ));
        }
    }

    fn action_recycle_empty(&mut self) {
        if self.tab().recycle_entries.is_empty() && self.tab().recycle_summary.0 == 0 {
            self.disarm_confirm();
            self.set_status("回收站为空");
            return;
        }
        if !self.is_confirm_armed(DangerConfirmKind::EmptyRecycleBin) {
            self.arm_confirm(DangerConfirmKind::EmptyRecycleBin);
            return;
        }
        self.disarm_confirm();
        self.enqueue_shell_op(PendingShellOp::EmptyRecycleBin);
    }

    fn action_properties(&mut self) {
        if matches!(self.tab().location, Location::RecycleBin) {
            return;
        }
        let target = self
            .tab()
            .selected_entries()
            .first()
            .map(|e| e.path.clone())
            .or_else(|| match &self.tab().location {
                Location::Dir(d) | Location::ZipArchive(d) => Some(d.clone()),
                Location::ThisPc | Location::RecycleBin => None,
            });
        if let Some(p) = target {
            self.enqueue_shell_op(PendingShellOp::Properties { path: p });
        }
    }

    fn action_terminal(&mut self) {
        match &self.tab().location {
            Location::Dir(d) => {
                let _ = open_terminal_here(d);
            }
            Location::ZipArchive(p) => {
                if let Some(parent) = p.parent() {
                    open_terminal_here(parent);
                }
            }
            Location::ThisPc | Location::RecycleBin => {
                if let Ok(home) = std::env::var("USERPROFILE") {
                    open_terminal_here(PathBuf::from(home).as_path());
                }
            }
        }
    }

    fn action_native_explorer(&mut self) {
        if matches!(self.tab().location, Location::RecycleBin) {
            open_recycle_bin();
            return;
        }
        let sel = self.tab().selected_entries().first().map(|e| e.path.clone());
        let cur = match &self.tab().location {
            Location::Dir(d) => Some(d.clone()),
            Location::ZipArchive(p) => Some(p.clone()),
            Location::ThisPc | Location::RecycleBin => None,
        };
        open_in_native_explorer(sel.as_deref(), cur.as_deref());
    }

    fn action_extract_zip(&mut self, explicit_zip: Option<PathBuf>, navigate_into: bool) {
        let zip_path = explicit_zip.or_else(|| match &self.tab().location {
            Location::ZipArchive(p) => Some(p.clone()),
            Location::Dir(_) => {
                let sel = self.tab().selected_entries();
                if sel.len() == 1 && !sel[0].is_dir && is_zip_path(&sel[0].path) {
                    Some(sel[0].path.clone())
                } else {
                    None
                }
            }
            Location::ThisPc | Location::RecycleBin => None,
        });
        let Some(zip_path) = zip_path else {
            self.set_status("请先选中单个 .zip 压缩包");
            return;
        };
        if self
            .archive_in_flight
            .compare_exchange(false, true, AtomicOrdering::AcqRel, AtomicOrdering::Acquire)
            .is_err()
        {
            self.set_status("已有压缩/解压操作正在进行中");
            return;
        }
        let zip_name = zip_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("压缩包")
            .to_string();
        let my_gen = self.archive_gen.fetch_add(1, AtomicOrdering::AcqRel) + 1;
        let origin_tab_id = self.tab().id;
        let origin_loc = self.tab().location.clone();
        self.set_status(format!("正在解压「{zip_name}」..."));

        let gen_arc = self.archive_gen.clone();
        let alive = self.window_alive.clone();
        let queue = self.pending_archive_ops.clone();
        let in_flight = self.archive_in_flight.clone();
        let raw_hwnd = self.hwnd.0 as isize;
        if std::thread::Builder::new()
            .name("macexplorer-zip-extract".into())
            .spawn(move || {
                let _in_flight_guard = AtomicFlagReset(in_flight);
                let result = extract_zip_to_folder(&zip_path);
                if gen_arc.load(AtomicOrdering::Acquire) != my_gen || !alive.load(AtomicOrdering::Acquire) {
                    return;
                }
                {
                    let mut q = lock_recover(&queue);
                    if gen_arc.load(AtomicOrdering::Acquire) == my_gen {
                        q.push_back(ArchiveOpResult {
                            gen: my_gen,
                            kind: ArchiveOpKind::ExtractZip {
                                origin_tab_id,
                                origin_loc,
                                navigate_into,
                            },
                            result,
                        });
                    }
                }
                if gen_arc.load(AtomicOrdering::Acquire) == my_gen && alive.load(AtomicOrdering::Acquire) {
                    unsafe {
                        let _ = PostMessageW(HWND(raw_hwnd as *mut _), WM_ARCHIVE_DONE, WPARAM(0), LPARAM(0));
                    }
                }
            })
            .is_err()
        {
            self.archive_in_flight.store(false, AtomicOrdering::Release);
            self.set_status("无法启动后台解压线程");
        }
    }

    fn action_compress_to_zip(&mut self) {
        let Location::Dir(dest_dir) = self.tab().location.clone() else {
            return;
        };
        let paths: Vec<PathBuf> = self
            .tab()
            .selected_entries()
            .into_iter()
            .map(|e| e.path.clone())
            .collect();
        if paths.is_empty() {
            self.set_status("请先选中要压缩的文件或文件夹");
            return;
        }
        if self
            .archive_in_flight
            .compare_exchange(false, true, AtomicOrdering::AcqRel, AtomicOrdering::Acquire)
            .is_err()
        {
            self.set_status("已有压缩/解压操作正在进行中");
            return;
        }
        let my_gen = self.archive_gen.fetch_add(1, AtomicOrdering::AcqRel) + 1;
        let origin_tab_id = self.tab().id;
        self.set_status(format!("正在压缩 {} 项为 ZIP...", paths.len()));

        let gen_arc = self.archive_gen.clone();
        let alive = self.window_alive.clone();
        let queue = self.pending_archive_ops.clone();
        let in_flight = self.archive_in_flight.clone();
        let raw_hwnd = self.hwnd.0 as isize;
        if std::thread::Builder::new()
            .name("macexplorer-zip-compress".into())
            .spawn(move || {
                let _in_flight_guard = AtomicFlagReset(in_flight);
                let result = compress_paths_to_zip(&paths, &dest_dir);
                if gen_arc.load(AtomicOrdering::Acquire) != my_gen || !alive.load(AtomicOrdering::Acquire) {
                    return;
                }
                {
                    let mut q = lock_recover(&queue);
                    if gen_arc.load(AtomicOrdering::Acquire) == my_gen {
                        q.push_back(ArchiveOpResult {
                            gen: my_gen,
                            kind: ArchiveOpKind::CompressToZip {
                                origin_tab_id,
                                dest_dir,
                            },
                            result,
                        });
                    }
                }
                if gen_arc.load(AtomicOrdering::Acquire) == my_gen && alive.load(AtomicOrdering::Acquire) {
                    unsafe {
                        let _ = PostMessageW(HWND(raw_hwnd as *mut _), WM_ARCHIVE_DONE, WPARAM(0), LPARAM(0));
                    }
                }
            })
            .is_err()
        {
            self.archive_in_flight.store(false, AtomicOrdering::Release);
            self.set_status("无法启动后台压缩线程");
        }
    }

    fn on_drop_files(&mut self, hdrop: HDROP) {
        struct DropGuard(HDROP);
        impl Drop for DropGuard {
            fn drop(&mut self) {
                unsafe {
                    DragFinish(self.0);
                }
            }
        }
        let _guard = DropGuard(hdrop);
        if self.standby {
            return;
        }

        let count = (unsafe { DragQueryFileW(hdrop, 0xFFFF_FFFF, None) } as usize).min(MAX_DROP_FILES);
        let mut raw_paths = Vec::with_capacity(count.min(256));
        for i in 0..count as u32 {
            let len = unsafe { DragQueryFileW(hdrop, i, None) };
            if len == 0 {
                continue;
            }
            let mut buf = vec![0u16; len as usize + 1];
            let got = unsafe { DragQueryFileW(hdrop, i, Some(&mut buf)) };
            if got > 0 {
                raw_paths.push(PathBuf::from(String::from_utf16_lossy(&buf[..got as usize])));
            }
        }

        let total_dropped = raw_paths.len();
        let paths: Vec<PathBuf> = raw_paths
            .into_iter()
            .filter(|p| !is_unc_or_device_path(p) && !has_control_chars(p))
            .collect();
        if paths.is_empty() {
            if total_dropped > 0 {
                self.set_status("已阻止拖入远程 UNC 或设备路径");
                self.render();
            }
            return;
        }

        match self.tab().location.clone() {
            Location::Dir(dest) => {
                let is_move = key_down(VK_SHIFT.0) && paths_on_same_drive(&paths, &dest);
                self.enqueue_shell_op(PendingShellOp::Transfer {
                    paths,
                    dest,
                    is_move,
                    show_dest_name: false,
                });
            }
            Location::RecycleBin => {
                self.enqueue_shell_op(PendingShellOp::Delete {
                    paths,
                    permanent: false,
                    from_drop_to_recycle: true,
                });
            }
            Location::ThisPc | Location::ZipArchive(_) => {
                self.set_status("请将外部文件拖放到具体文件夹或回收站中");
            }
        }
        self.render();
    }

    fn on_lbutton_up(&mut self, x: f32, y: f32) {
        if self.dragging_scrollbar.take().is_some() {
            unsafe {
                let _ = ReleaseCapture();
            }
            self.render();
            return;
        }
        if let Some(drag) = self.drag_state.take() {
            unsafe {
                let _ = ReleaseCapture();
            }
            self.drag_drop_target = None;
            if drag.active {
                // Scrolling or changing the layout can move a different folder under the cursor.
                if let Some(drop_target) = self.resolve_drop_target(x, y, &drag.paths) {
                    let target_dir = drop_target.dir().to_path_buf();
                    let is_copy = key_down(VK_CONTROL.0);
                    self.enqueue_shell_op(PendingShellOp::Transfer {
                        paths: drag.paths,
                        dest: target_dir,
                        is_move: !is_copy,
                        show_dest_name: true,
                    });
                }
            } else if drag.clicked_was_selected && !key_down(VK_CONTROL.0) && !key_down(VK_SHIFT.0) {
                self.select_row(drag.clicked_row, false, false);
            }
            self.render();
        }
    }

    fn select_row(&mut self, row: usize, ctrl: bool, shift: bool) {
        let Some(key) = self
            .tab()
            .filtered
            .get(row)
            .and_then(|&eidx| self.tab().entries.get(eidx))
            .map(|e| self.tab().selection_key_for(e))
        else {
            return;
        };
        self.disarm_confirm();
        if shift {
            let anchor = self.tab().anchor_row.unwrap_or(row);
            let (lo, hi) = if anchor <= row { (anchor, row) } else { (row, anchor) };
            let keys: Vec<String> = (lo..=hi)
                .filter_map(|r| {
                    self.tab()
                        .filtered
                        .get(r)
                        .and_then(|&i| self.tab().entries.get(i))
                        .map(|e| self.tab().selection_key_for(e))
                })
                .collect();
            let selection = self.tab_mut().selection_mut();
            if !ctrl {
                selection.clear();
            }
            selection.extend(keys);
            self.tab_mut().cursor_row = Some(row);
        } else if ctrl {
            if !self.tab_mut().selection_mut().remove(&key) {
                self.tab_mut().selection_mut().insert(key);
            }
            self.tab_mut().anchor_row = Some(row);
            self.tab_mut().cursor_row = Some(row);
        } else {
            self.tab_mut().selection_mut().clear();
            self.tab_mut().selection_mut().insert(key);
            self.tab_mut().anchor_row = Some(row);
            self.tab_mut().cursor_row = Some(row);
        }
    }

    fn execute_ctx_cmd(&mut self, cmd: CtxCmd) {
        let target = self.ctx_target_entry.take();
        self.ctx_menu = None;
        let current_dir = match &self.tab().location {
            Location::Dir(d) => Some(d.clone()),
            Location::ZipArchive(p) => p.parent().map(|pp| pp.to_path_buf()),
            Location::ThisPc | Location::RecycleBin => None,
        };
        match cmd {
            CtxCmd::Open => {
                if let Some(e) = target {
                    self.activate_entry(&e);
                }
            }
            CtxCmd::OpenNewTab => {
                if let Some(e) = target {
                    if e.is_dir {
                        self.open_new_tab(Location::Dir(e.path));
                    }
                }
            }
            CtxCmd::Copy => self.action_copy(ClipboardMode::Copy),
            CtxCmd::Cut => self.action_copy(ClipboardMode::Cut),
            CtxCmd::Paste => self.action_paste(),
            CtxCmd::Rename => self.begin_rename(),
            CtxCmd::Delete => self.action_delete(false),
            CtxCmd::ExtractZip => {
                let explicit = target.filter(|e| !e.is_dir && is_zip_path(&e.path)).map(|e| e.path);
                self.action_extract_zip(explicit, false);
            }
            CtxCmd::CompressToZip => self.action_compress_to_zip(),
            CtxCmd::NewFolder => self.action_new_folder(),
            CtxCmd::Terminal => {
                let target_ref = target.as_ref().map(|e| (e.path.as_path(), e.is_dir));
                if let Some(dir) = resolve_ctx_terminal_dir(target_ref, current_dir.as_deref()) {
                    open_terminal_here(&dir);
                }
            }
            CtxCmd::NativeExplorer => {
                let (sel, fallback) = resolve_ctx_native_explorer_target(
                    target.as_ref().map(|e| e.path.as_path()),
                    current_dir.as_deref(),
                );
                open_in_native_explorer(sel.as_deref(), fallback.as_deref());
            }
            CtxCmd::Properties => {
                if let Some(p) = resolve_ctx_properties_target(
                    target.as_ref().map(|e| e.path.as_path()),
                    current_dir.as_deref(),
                ) {
                    self.enqueue_shell_op(PendingShellOp::Properties { path: p });
                }
            }
            CtxCmd::Restore => self.action_recycle_restore_selected(),
            CtxCmd::RestoreAll => self.action_recycle_restore_all(),
            CtxCmd::PermanentDelete => self.action_recycle_permanent_delete(),
            CtxCmd::EmptyRecycleBin => self.action_recycle_empty(),
            CtxCmd::NativeRecycleBin => {
                let _ = open_recycle_bin();
            }
        }
        self.render();
    }

    fn on_lbutton_down(&mut self, x: f32, y: f32) {
        // 0. If floating Liquid Glass context menu is open, handle click on menu item or dismiss cleanly
        if let Some(ref menu) = self.ctx_menu {
            let layout = compute_layout(
                menu.anchor_x,
                menu.anchor_y,
                self.width as f32,
                self.height as f32,
                self.dpi,
                &menu.items,
            );
            if let Some((_, cmd)) = layout.hit_test(&menu.items, x, y) {
                self.execute_ctx_cmd(cmd);
                return;
            }
            if layout.contains(x, y) {
                // Clicked a disabled item or padding inside the menu — keep menu open without leaking click
                return;
            }
            self.dismiss_ctx_menu();
            self.render();
            return;
        }

        // 1. Check interactive scrollbar first
        if self.scrollbar_thumb.is_some() && self.scrollbar_track.contains(x, y) {
            let track = self.scrollbar_track;
            if let Some(thumb) = self.scrollbar_thumb {
                if thumb.contains(x, y) {
                    self.dragging_scrollbar = Some((y, self.viewport.scroll_y));
                } else {
                    let frac = ((y - track.y - thumb.h * 0.5) / (track.h - thumb.h).max(1.0)).clamp(0.0, 1.0);
                    let target = frac * self.viewport.max_scroll();
                    self.viewport.set_scroll(target);
                    self.tab_mut().scroll_y = self.viewport.scroll_y;
                    self.dragging_scrollbar = Some((y, self.viewport.scroll_y));
                }
                unsafe {
                    SetCapture(self.hwnd);
                }
                self.render();
                return;
            }
        }

        // 2. Hit spots
        let hit = self
            .hit_spots
            .iter()
            .rev()
            .find(|(_, r)| r.contains(x, y))
            .map(|(id, _)| *id);

        if let Some(id) = hit {
            match id {
                HitId::Tab(i) => {
                    if i < self.tabs.len() {
                        self.active_tab = i;
                        self.location_changed();
                    }
                }
                HitId::TabClose(i) => self.close_tab(i),
                HitId::NewTab => self.open_new_tab(Location::ThisPc),
                HitId::WinMin => unsafe {
                    // Post WM_SYSCOMMAND asynchronously so WM_SIZE / WM_ACTIVATE never re-enter
                    // wndproc while APP.borrow_mut() is held.
                    let _ = PostMessageW(self.hwnd, WM_SYSCOMMAND, WPARAM(SC_MINIMIZE as usize), LPARAM(0));
                },
                HitId::WinMax => unsafe {
                    let sc = if IsZoomed(self.hwnd).as_bool() {
                        SC_RESTORE
                    } else {
                        SC_MAXIMIZE
                    };
                    let _ = PostMessageW(self.hwnd, WM_SYSCOMMAND, WPARAM(sc as usize), LPARAM(0));
                },
                HitId::WinClose => {
                    if self.smoke_only {
                        unsafe {
                            let _ = PostMessageW(self.hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
                        }
                    } else {
                        self.enter_standby();
                        return;
                    }
                }
                HitId::NavBack => {
                    self.go_back_current();
                }
                HitId::NavForward => {
                    self.go_forward_current();
                }
                HitId::NavUp => {
                    if let Some(parent) = self.tab().location.parent() {
                        self.navigate_current(parent);
                    }
                }
                HitId::NavRefresh => {
                    self.refresh_current();
                    self.set_status("已刷新");
                }
                HitId::Breadcrumb(ci) => {
                    if let Some((_, loc)) = self.current_crumbs.get(ci).cloned() {
                        self.navigate_current(loc);
                    }
                }
                HitId::AddressBarBlank => {
                    let cur = self.tab().location.display_path();
                    self.utf16_decoder.reset();
                    self.focus = InputFocus::AddressBar {
                        input: TextInputState::new_select_all(cur, ADDRESS_BAR_MAX_CHARS),
                    };
                }
                HitId::SearchBox => {
                    let cur = self.tab().search.clone();
                    self.utf16_decoder.reset();
                    self.focus = InputFocus::SearchBox {
                        input: TextInputState::new_at_end(cur, SEARCH_BOX_MAX_CHARS),
                    };
                }
                HitId::ClearSearch => {
                    self.tab_mut().search.clear();
                    self.apply_search();
                    self.focus = InputFocus::None;
                }
                HitId::ActNewFolder => self.action_new_folder(),
                HitId::ActRename => self.begin_rename(),
                HitId::ActCopy => self.action_copy(ClipboardMode::Copy),
                HitId::ActPaste => self.action_paste(),
                HitId::ActDelete => self.action_delete(key_down(VK_SHIFT.0)),
                HitId::ActProperties => self.action_properties(),
                HitId::ActTerminal => self.action_terminal(),
                HitId::ActToggleHidden => {
                    self.disarm_confirm();
                    self.cancel_drag();
                    self.show_hidden = !self.show_hidden;
                    let sh = self.show_hidden;
                    for t in &mut self.tabs {
                        t.rebuild_filter(sh);
                    }
                    self.set_status(if self.show_hidden { "已显示隐藏文件和系统项" } else { "已隐藏系统及隐藏项" });
                }
                HitId::ActToggleDensity => {
                    self.density = match self.density {
                        ViewDensity::Comfortable => ViewDensity::Compact,
                        ViewDensity::Compact => ViewDensity::Grid,
                        ViewDensity::Grid => ViewDensity::Comfortable,
                    };
                    self.tab_mut().scroll_y = 0.0;
                    self.viewport.set_scroll(0.0);
                }
                HitId::ActExtractZip => self.action_extract_zip(None, true),
                HitId::ActOpenExternal => {
                    if let Location::ZipArchive(ref p) = self.tab().location {
                        open_with_shell(p);
                    }
                }
                HitId::ActNativeExplorer => self.action_native_explorer(),
                HitId::ActRestore => self.action_recycle_restore_selected(),
                HitId::ActRestoreAll => self.action_recycle_restore_all(),
                HitId::ActPermanentDelete => self.action_recycle_permanent_delete(),
                HitId::ActEmptyRecycleBin => self.action_recycle_empty(),
                HitId::ActNativeRecycleBin => {
                    let _ = open_recycle_bin();
                }
                HitId::SidebarPlace(i) | HitId::QuickCard(i) => {
                    if let Some(p) = self.places.get(i).cloned() {
                        match p.target {
                            QuickTarget::Location(loc) => self.navigate_current(loc),
                        }
                    }
                }
                HitId::SidebarDrive(i) | HitId::DriveCard(i) => {
                    if let Some(d) = self.drives.get(i).cloned() {
                        self.navigate_current(Location::Dir(PathBuf::from(d.root)));
                    }
                }
                HitId::Sort(k) => {
                    let sh = self.show_hidden;
                    let t = self.tab_mut();
                    if t.sort_key == k {
                        t.sort_desc = !t.sort_desc;
                    } else {
                        t.sort_key = k;
                        t.sort_desc = k == SortKey::Modified || k == SortKey::Size;
                    }
                    t.rebuild_filter(sh);
                }
                HitId::CtxAction(cmd) => {
                    self.execute_ctx_cmd(cmd);
                    return;
                }
            }
            self.render();
            return;
        }

        // 3. File list / grid item click (+ arm in-window drag in Location::Dir)
        if !matches!(self.tab().location, Location::ThisPc) && self.list_rect.contains(x, y) {
            if matches!(self.focus, InputFocus::Rename { .. }) {
                self.commit_rename();
            } else {
                self.focus = InputFocus::None;
            }
            if let Some(row) = self.hit_test_file_item(x, y) {
                let ctrl = key_down(VK_CONTROL.0);
                let shift = key_down(VK_SHIFT.0);
                let preserve_multi = self.tab().defer_selection_for_drag(row, ctrl, shift);
                if !preserve_multi {
                    self.select_row(row, ctrl, shift);
                }
                if matches!(self.tab().location, Location::Dir(_)) {
                    let paths: Vec<PathBuf> = self
                        .tab()
                        .selected_entries()
                        .into_iter()
                        .map(|e| e.path.clone())
                        .collect();
                    if !paths.is_empty() {
                        self.drag_state = Some(DragState {
                            start_x: x,
                            start_y: y,
                            cur_x: x,
                            cur_y: y,
                            active: false,
                            paths,
                            clicked_row: row,
                            clicked_was_selected: preserve_multi,
                        });
                        self.drag_drop_target = None;
                        unsafe {
                            SetCapture(self.hwnd);
                        }
                    }
                }
            } else {
                self.tab_mut().selection_mut().clear();
                self.disarm_confirm();
            }
            self.render();
        } else if self.focus != InputFocus::None {
            self.focus = InputFocus::None;
            self.render();
        }
    }

    fn on_lbutton_dblclk(&mut self, x: f32, y: f32) {
        self.cancel_drag();
        if self.ctx_menu.is_some() {
            self.dismiss_ctx_menu();
            self.render();
            return;
        }
        if let Some(row) = self.hit_test_file_item(x, y) {
            if let Some(entry) = self
                .tab()
                .filtered
                .get(row)
                .and_then(|&eidx| self.tab().entries.get(eidx))
                .cloned()
            {
                self.activate_entry(&entry);
                self.render();
            }
        }
    }

    fn on_mbutton_up(&mut self, x: f32, y: f32) {
        if self.ctx_menu.is_some() {
            self.dismiss_ctx_menu();
            self.render();
            return;
        }
        // Middle-click a tab to close it, or middle-click a folder to open in a new tab!
        if let Some((HitId::Tab(i), _)) = self.hit_spots.iter().rev().find(|(_, r)| r.contains(x, y)) {
            let idx = *i;
            self.close_tab(idx);
            self.render();
            return;
        }
        if matches!(self.tab().location, Location::Dir(_)) {
            if let Some(row) = self.hit_test_file_item(x, y) {
                if let Some(entry) = self
                    .tab()
                    .filtered
                    .get(row)
                    .and_then(|&eidx| self.tab().entries.get(eidx))
                    .cloned()
                {
                    if entry.is_dir {
                        self.open_new_tab(Location::Dir(entry.path));
                        self.render();
                    }
                }
            }
        }
    }

    fn on_rbutton_up(&mut self, x: f32, y: f32) {
        self.cancel_drag();
        self.dismiss_ctx_menu();
        let in_dir = matches!(self.tab().location, Location::Dir(_));
        let in_recycle = matches!(self.tab().location, Location::RecycleBin);
        if (!in_dir && !in_recycle) || !self.list_rect.contains(x, y) {
            self.render();
            return;
        }
        let clicked_entry = self.hit_test_file_item(x, y).and_then(|row| {
            let entry = self
                .tab()
                .filtered
                .get(row)
                .and_then(|&eidx| self.tab().entries.get(eidx))
                .cloned()?;
            if !self.tab().is_selected(&entry) {
                self.select_row(row, false, false);
            }
            Some(entry)
        });

        let has_sel = !self.tab().selected_names.is_empty();
        let items = if in_recycle {
            let has_any = !self.tab().recycle_entries.is_empty() || self.tab().recycle_summary.0 > 0;
            build_recycle_bin_menu_items(has_sel, has_any)
        } else {
            let has_clip = self.has_any_clipboard_files();
            let sel = self.tab().selected_entries();
            let single_zip_selected = clicked_entry.is_some()
                && sel.len() == 1
                && sel.first().is_some_and(|e| !e.is_dir && is_zip_path(&e.path));
            build_explorer_menu_items(
                clicked_entry.as_ref().map(|e| e.is_dir),
                has_sel,
                has_clip,
                single_zip_selected,
            )
        };
        self.ctx_target_entry = clicked_entry;
        self.ctx_menu = Some(ContextMenuState {
            anchor_x: x,
            anchor_y: y,
            items,
        });
        self.hover_hit = None;
        self.hover_row = None;
        self.render();
    }

    fn on_mouse_move(&mut self, x: f32, y: f32) {
        if let Some((start_y, start_scroll)) = self.dragging_scrollbar {
            if let Some(thumb) = self.scrollbar_thumb {
                let travel = (self.scrollbar_track.h - thumb.h).max(1.0);
                let delta_scroll = (y - start_y) / travel * self.viewport.max_scroll();
                self.viewport.set_scroll(start_scroll + delta_scroll);
                self.tab_mut().scroll_y = self.viewport.scroll_y;
                self.render();
            }
            return;
        }

        if let Some(ref mut drag) = self.drag_state {
            drag.cur_x = x;
            drag.cur_y = y;
            let threshold = 8.0 * self.dpi;
            if !drag.active {
                let dx = x - drag.start_x;
                let dy = y - drag.start_y;
                if dx * dx + dy * dy >= threshold * threshold {
                    drag.active = true;
                }
            }
            if drag.active {
                self.update_drag_target();
                self.render();
            }
            return;
        }

        if !self.tracking_mouse {
            let mut tme = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: self.hwnd,
                dwHoverTime: 0,
            };
            unsafe {
                let _ = TrackMouseEvent(&mut tme);
            }
            self.tracking_mouse = true;
        }

        if let Some(ref menu) = self.ctx_menu {
            let layout = compute_layout(
                menu.anchor_x,
                menu.anchor_y,
                self.width as f32,
                self.height as f32,
                self.dpi,
                &menu.items,
            );
            let next_hit = layout
                .hit_test(&menu.items, x, y)
                .map(|(_, cmd)| HitId::CtxAction(cmd));
            if next_hit != self.hover_hit || self.hover_row.is_some() {
                self.hover_hit = next_hit;
                self.hover_row = None;
                self.render();
            }
            return;
        }

        let next_hit = self
            .hit_spots
            .iter()
            .rev()
            .find(|(_, r)| r.contains(x, y))
            .map(|(id, _)| *id);
        let next_row = self.hit_test_file_item(x, y);
        if next_hit != self.hover_hit || next_row != self.hover_row {
            self.hover_hit = next_hit;
            self.hover_row = next_row;
            self.render();
        }
    }

    fn on_char(&mut self, ch: char) {
        if self.ctx_menu.is_some() {
            return;
        }
        if ch.is_control() {
            return;
        }
        let in_this_pc = matches!(self.tab().location, Location::ThisPc);
        match &mut self.focus {
            InputFocus::AddressBar { input } | InputFocus::Rename { input, .. } => {
                if input.insert_char(ch) {
                    self.render();
                }
            }
            InputFocus::SearchBox { input } => {
                if !key_down(VK_CONTROL.0)
                    && !key_down(VK_MENU.0)
                    && !in_this_pc
                    && input.insert_char(ch)
                {
                    let updated = input.buf.clone();
                    self.tab_mut().search = updated;
                    self.apply_search();
                    self.render();
                }
            }
            InputFocus::None => {
                if !key_down(VK_CONTROL.0)
                    && !key_down(VK_MENU.0)
                    && !in_this_pc
                    && self.tab().search.chars().count() < SEARCH_BOX_MAX_CHARS
                {
                    self.tab_mut().search.push(ch);
                    self.apply_search();
                    self.render();
                }
            }
        }
    }

    fn handle_text_input_keydown(input: &mut TextInputState, vk: u16, ctrl: bool, shift: bool, hwnd: HWND) -> Option<bool> {
        if ctrl {
            match vk as u8 as char {
                'A' => {
                    input.select_all();
                    return Some(false);
                }
                'C' => {
                    let text = input.copy_text().to_string();
                    if !text.is_empty() {
                        let _ = write_clipboard_text(hwnd, &text);
                    }
                    return Some(false);
                }
                'X' => {
                    if let Some(cut) = input.cut_text() {
                        let _ = write_clipboard_text(hwnd, &cut);
                        return Some(true);
                    }
                    return Some(false);
                }
                'V' => {
                    if let Some(clip) = read_clipboard_text(hwnd) {
                        return Some(input.insert_str(&clip));
                    }
                    return Some(false);
                }
                _ => return None,
            }
        }
        match vk {
            x if x == VK_BACK.0 => Some(input.backspace()),
            x if x == VK_DELETE.0 => Some(input.delete_forward()),
            x if x == VK_LEFT.0 => {
                input.move_left(shift);
                Some(false)
            }
            x if x == VK_RIGHT.0 => {
                input.move_right(shift);
                Some(false)
            }
            x if x == VK_HOME.0 => {
                input.move_home(shift);
                Some(false)
            }
            x if x == VK_END.0 => {
                input.move_end(shift);
                Some(false)
            }
            _ => None,
        }
    }

    /// Handle `WM_KEYDOWN` / `WM_SYSKEYDOWN`. Returns `true` when the key/shortcut was consumed
    /// so `WM_SYSKEYDOWN` returns `LRESULT(0)` instead of falling through to `DefWindowProcW`.
    fn on_keydown(&mut self, vk: u16) -> bool {
        self.utf16_decoder.reset();
        if self.ctx_menu.is_some() {
            if vk == VK_ESCAPE.0 {
                self.dismiss_ctx_menu();
                self.render();
                return true;
            }
            return false;
        }

        let ctrl = key_down(VK_CONTROL.0);
        let shift = key_down(VK_SHIFT.0);
        let alt = key_down(VK_MENU.0);
        let hwnd = self.hwnd;

        // Text-edit focus handling first
        match &mut self.focus {
            InputFocus::AddressBar { input } => {
                if vk == VK_RETURN.0 {
                    let raw = input.buf.clone();
                    self.focus = InputFocus::None;
                    if let Some(loc) = resolve_user_location(&raw) {
                        self.navigate_current(loc);
                    } else {
                        self.set_status(format!("路径不存在：{raw}"));
                    }
                    self.render();
                    return true;
                } else if vk == VK_ESCAPE.0 {
                    self.focus = InputFocus::None;
                    self.render();
                    return true;
                } else if !alt
                    && Self::handle_text_input_keydown(input, vk, ctrl, shift, hwnd).is_some()
                {
                    self.render();
                    return true;
                }
                return false;
            }
            InputFocus::Rename { input, .. } => {
                if vk == VK_RETURN.0 {
                    self.commit_rename();
                    self.render();
                    return true;
                } else if vk == VK_ESCAPE.0 {
                    self.focus = InputFocus::None;
                    self.set_status("已取消重命名");
                    self.render();
                    return true;
                } else if !alt
                    && Self::handle_text_input_keydown(input, vk, ctrl, shift, hwnd).is_some()
                {
                    self.render();
                    return true;
                }
                return false;
            }
            InputFocus::SearchBox { input } => {
                if vk == VK_ESCAPE.0 {
                    self.tab_mut().search.clear();
                    self.apply_search();
                    self.focus = InputFocus::None;
                    self.render();
                    return true;
                } else if vk == VK_RETURN.0 {
                    self.focus = InputFocus::None;
                    self.render();
                    return true;
                } else if !alt {
                    if let Some(modified) = Self::handle_text_input_keydown(input, vk, ctrl, shift, hwnd) {
                        if modified {
                            let updated = input.buf.clone();
                            self.tab_mut().search = updated;
                            self.apply_search();
                        }
                        self.render();
                        return true;
                    }
                }
                if !ctrl && !alt {
                    return false;
                }
            }
            InputFocus::None => {}
        }

        // Global shortcuts
        if ctrl {
            match vk as u8 as char {
                'T' => {
                    self.open_new_tab(Location::ThisPc);
                    self.render();
                    return true;
                }
                'W' => {
                    let idx = self.active_tab;
                    self.close_tab(idx);
                    self.render();
                    return true;
                }
                'L' => {
                    let cur = self.tab().location.display_path();
                    self.focus = InputFocus::AddressBar {
                        input: TextInputState::new_select_all(cur, ADDRESS_BAR_MAX_CHARS),
                    };
                    self.render();
                    return true;
                }
                'F' => {
                    let cur = self.tab().search.clone();
                    self.focus = InputFocus::SearchBox {
                        input: TextInputState::new_at_end(cur, SEARCH_BOX_MAX_CHARS),
                    };
                    self.render();
                    return true;
                }
                'A' => {
                    let all: Vec<String> = self
                        .tab()
                        .filtered
                        .iter()
                        .filter_map(|&i| self.tab().entries.get(i))
                        .map(|e| self.tab().selection_key_for(e))
                        .collect();
                    let selected = self.tab_mut().selection_mut();
                    selected.clear();
                    selected.extend(all);
                    self.disarm_confirm();
                    self.render();
                    return true;
                }
                'C' => {
                    self.action_copy(ClipboardMode::Copy);
                    self.render();
                    return true;
                }
                'X' => {
                    self.action_copy(ClipboardMode::Cut);
                    self.render();
                    return true;
                }
                'V' => {
                    self.action_paste();
                    self.render();
                    return true;
                }
                'H' => {
                    self.disarm_confirm();
                    self.cancel_drag();
                    self.show_hidden = !self.show_hidden;
                    let sh = self.show_hidden;
                    for t in &mut self.tabs {
                        t.rebuild_filter(sh);
                    }
                    self.render();
                    return true;
                }
                'N' if shift => {
                    self.action_new_folder();
                    self.render();
                    return true;
                }
                _ if vk == VK_TAB.0 => {
                    if self.tabs.len() > 1 {
                        self.active_tab = if shift {
                            (self.active_tab + self.tabs.len() - 1) % self.tabs.len()
                        } else {
                            (self.active_tab + 1) % self.tabs.len()
                        };
                        self.location_changed();
                        self.render();
                    }
                    return true;
                }
                _ => {}
            }
        }

        if alt {
            if vk == VK_LEFT.0 {
                if self.go_back_current() {
                    self.render();
                }
                return true;
            }
            if vk == VK_RIGHT.0 {
                if self.go_forward_current() {
                    self.render();
                }
                return true;
            }
            if vk == VK_UP.0 {
                if let Some(p) = self.tab().location.parent() {
                    self.navigate_current(p);
                    self.render();
                }
                return true;
            }
            if vk == b'D' as u16 {
                let cur = self.tab().location.display_path();
                self.focus = InputFocus::AddressBar {
                    input: TextInputState::new_select_all(cur, ADDRESS_BAR_MAX_CHARS),
                };
                self.render();
                return true;
            }
            // Leave unhandled Alt combinations (e.g. Alt+F4, Alt+Space) for DefWindowProcW.
            return false;
        }

        match vk {
            x if x == VK_F5.0 => {
                self.refresh_current();
                self.set_status("已刷新");
                self.render();
                true
            }
            x if x == VK_F2.0 => {
                self.begin_rename();
                self.render();
                true
            }
            x if x == VK_DELETE.0 => {
                if matches!(self.tab().location, Location::RecycleBin) {
                    self.action_recycle_permanent_delete();
                } else {
                    self.action_delete(shift);
                }
                self.render();
                true
            }
            x if x == VK_BACK.0 => {
                if !self.tab().search.is_empty() {
                    self.tab_mut().search.pop();
                    self.apply_search();
                    self.render();
                } else if let Some(parent) = self.tab().location.parent() {
                    self.navigate_current(parent);
                    self.render();
                }
                true
            }
            x if x == VK_ESCAPE.0 => {
                if self.drag_state.is_some() {
                    self.cancel_drag();
                    self.set_status("已取消拖拽");
                } else if self.danger_confirm.is_some() {
                    self.disarm_confirm();
                    self.set_status("已取消确认");
                } else if !self.tab().search.is_empty() {
                    self.tab_mut().search.clear();
                    self.apply_search();
                } else {
                    self.tab_mut().selection_mut().clear();
                }
                self.render();
                true
            }
            x if x == VK_RETURN.0 => {
                if let Some(entry) = self.tab().selected_entries().first().copied().cloned() {
                    self.activate_entry(&entry);
                    self.render();
                }
                true
            }
            x if x == VK_UP.0
                || x == VK_DOWN.0
                || x == VK_LEFT.0
                || x == VK_RIGHT.0
                || x == VK_HOME.0
                || x == VK_END.0
                || x == VK_PRIOR.0
                || x == VK_NEXT.0 =>
            {
                let len = self.tab().filtered.len();
                if len == 0 {
                    return true;
                }
                let is_grid = self.density == ViewDensity::Grid;
                if !is_grid && (x == VK_LEFT.0 || x == VK_RIGHT.0) {
                    return false;
                }
                let cols = if is_grid { self.grid_metrics.cols.max(1) } else { 1 };
                let page_rows = (self.viewport.viewport_height / self.viewport.row_height)
                    .floor()
                    .max(1.0) as usize;
                let page = page_rows * cols;
                let cur = self.tab().cursor_row.unwrap_or(0);
                let next = if x == VK_LEFT.0 {
                    cur.saturating_sub(1)
                } else if x == VK_RIGHT.0 {
                    cur.saturating_add(1).min(len - 1)
                } else if x == VK_UP.0 {
                    cur.saturating_sub(cols)
                } else if x == VK_DOWN.0 {
                    cur.saturating_add(cols).min(len - 1)
                } else if x == VK_HOME.0 {
                    0
                } else if x == VK_END.0 {
                    len - 1
                } else if x == VK_PRIOR.0 {
                    cur.saturating_sub(page)
                } else {
                    cur.saturating_add(page).min(len - 1)
                };
                self.select_row(next, false, shift);
                self.viewport.ensure_row_visible(next / cols);
                self.tab_mut().scroll_y = self.viewport.scroll_y;
                self.render();
                true
            }
            _ => false,
        }
    }

    fn hit_test_nc(&self, screen_x: i32, screen_y: i32) -> isize {
        let mut pt = POINT { x: screen_x, y: screen_y };
        unsafe {
            let _ = ScreenToClient(self.hwnd, &mut pt);
        }
        let x = pt.x as f32;
        let y = pt.y as f32;
        let w = self.width as f32;
        let h = self.height as f32;
        let is_zoomed = unsafe { IsZoomed(self.hwnd).as_bool() };
        if !is_zoomed {
            let b = (7.0 * self.dpi).round();

            let left = x < b;
            let right = x >= w - b;
            let top = y < b;
            let bottom = y >= h - b;

            if top && left {
                return HTTOPLEFT as isize;
            }
            if top && right {
                return HTTOPRIGHT as isize;
            }
            if bottom && left {
                return HTBOTTOMLEFT as isize;
            }
            if bottom && right {
                return HTBOTTOMRIGHT as isize;
            }
            if left {
                return HTLEFT as isize;
            }
            if right {
                return HTRIGHT as isize;
            }
            if top {
                return HTTOP as isize;
            }
            if bottom {
                return HTBOTTOM as isize;
            }
        }

        let tabbar_h = (42.0 * self.dpi).round();
        if y < tabbar_h && !self.hit_spots.iter().any(|(_, r)| r.contains(x, y)) {
            return HTCAPTION as isize;
        }
        HTCLIENT as isize
    }
}

fn drive_bar_color(used_pct: f32) -> [f32; 4] {
    if used_pct >= 90.0 {
        [0.94, 0.30, 0.32, 0.92]
    } else if used_pct >= 78.0 {
        [0.96, 0.70, 0.22, 0.92]
    } else {
        [0.20, 0.62, 0.98, 0.92]
    }
}

fn lparam_xy(lp: LPARAM) -> (f32, f32) {
    let x = (lp.0 & 0xFFFF) as i16 as f32;
    let y = ((lp.0 >> 16) & 0xFFFF) as i16 as f32;
    (x, y)
}

/// Inset a maximized borderless (`WS_THICKFRAME`) window's client rect by the DPI-scaled standard
/// frame thickness (`SM_CXFRAME/SM_CYFRAME + SM_CXPADDEDBORDER`) so all 4 edges stay flush with
/// the monitor work area instead of clipping 7-8px offscreen or covering the taskbar.
fn inset_maximized_client_rect(rect: &mut RECT, cx_frame: i32, cy_frame: i32, padded_border: i32) {
    let pad = padded_border.max(0);
    let inset_x = cx_frame.max(0).saturating_add(pad);
    let inset_y = cy_frame.max(0).saturating_add(pad);
    rect.left = rect.left.saturating_add(inset_x);
    rect.right = rect.right.saturating_sub(inset_x);
    rect.top = rect.top.saturating_add(inset_y);
    rect.bottom = rect.bottom.saturating_sub(inset_y);
}

/// Execute a modal Win32 shell operation completely outside `APP.borrow_mut()`, then re-borrow
/// `APP` to apply the completion state so nested modal message loops never drop messages or panic.
fn run_deferred_shell_op(hwnd: HWND, op: PendingShellOp) {
    match op {
        PendingShellOp::Paste {
            mut clip,
            dest,
            before_seq,
            used_system,
        } => {
            let res = paste_items(hwnd, &clip, &dest);
            APP.with(|cell| {
                if let Ok(mut guard) = cell.try_borrow_mut() {
                    if let Some(app) = guard.as_mut() {
                        app.modal_op_in_flight = false;
                        if !app.window_alive.load(AtomicOrdering::Acquire) || app.standby {
                            return;
                        }
                        match res {
                            Ok(0) => app.set_status("所选项目已在目标文件夹中"),
                            Ok(count) => {
                                let skipped = clip.paths.len().saturating_sub(count);
                                if clip.mode == ClipboardMode::Cut {
                                    app.clipboard = None;
                                    app.clipboard_seq = None;
                                    if clipboard_sequence_number() == before_seq {
                                        if skipped > 0 {
                                            clip.paths.retain(|p| is_already_in_dir(p, &dest));
                                            app.set_file_clipboard(clip);
                                        } else if used_system {
                                            clear_system_clipboard_if_cut(app.hwnd);
                                        }
                                    }
                                }
                                app.refresh_current_on_fs_change();
                                if skipped == 0 {
                                    app.set_status(format!("已粘贴 {count} 项"));
                                } else {
                                    app.set_status(format!("已粘贴 {count} 项，跳过 {skipped} 个同目录项目"));
                                }
                            }
                            Err(e) => app.set_status(e),
                        }
                        app.render();
                    }
                }
            });
        }
        PendingShellOp::Delete {
            paths,
            permanent,
            from_drop_to_recycle,
        } => {
            let n = paths.len();
            let res = delete_items(hwnd, &paths, !permanent);
            APP.with(|cell| {
                if let Ok(mut guard) = cell.try_borrow_mut() {
                    if let Some(app) = guard.as_mut() {
                        app.modal_op_in_flight = false;
                        if !app.window_alive.load(AtomicOrdering::Acquire) || app.standby {
                            return;
                        }
                        match res {
                            Ok(()) => {
                                if !from_drop_to_recycle {
                                    app.tab_mut().selection_mut().clear();
                                }
                                app.refresh_current();
                                app.set_status(if permanent {
                                    format!("已永久删除 {n} 项")
                                } else {
                                    format!("已将 {n} 项移至回收站")
                                });
                            }
                            Err(e) => app.set_status(e),
                        }
                        app.render();
                    }
                }
            });
        }
        PendingShellOp::Transfer {
            paths,
            dest,
            is_move,
            show_dest_name,
        } => {
            let res = transfer_items_to_dir(hwnd, &paths, &dest, is_move);
            APP.with(|cell| {
                if let Ok(mut guard) = cell.try_borrow_mut() {
                    if let Some(app) = guard.as_mut() {
                        app.modal_op_in_flight = false;
                        if !app.window_alive.load(AtomicOrdering::Acquire) || app.standby {
                            return;
                        }
                        match res {
                            Ok(0) => app.set_status("所选项目已在目标文件夹中"),
                            Ok(count) => {
                                app.refresh_current_on_fs_change();
                                if show_dest_name {
                                    let dest_name = dest
                                        .file_name()
                                        .and_then(|s| s.to_str())
                                        .filter(|s| !s.is_empty())
                                        .map(|s| s.to_string())
                                        .unwrap_or_else(|| dest.to_string_lossy().to_string());
                                    app.set_status(format!(
                                        "已{} {count} 项至「{dest_name}」",
                                        if is_move { "移动" } else { "复制" },
                                    ));
                                } else {
                                    app.set_status(format!(
                                        "已{} {count} 项至当前文件夹",
                                        if is_move { "移动" } else { "复制" },
                                    ));
                                }
                            }
                            Err(e) => app.set_status(e),
                        }
                        app.render();
                    }
                }
            });
        }
        PendingShellOp::EmptyRecycleBin => {
            let res = empty_recycle_bin(hwnd);
            APP.with(|cell| {
                if let Ok(mut guard) = cell.try_borrow_mut() {
                    if let Some(app) = guard.as_mut() {
                        app.modal_op_in_flight = false;
                        if !app.window_alive.load(AtomicOrdering::Acquire) || app.standby {
                            return;
                        }
                        app.refresh_current();
                        match res {
                            Ok(()) => app.set_status("已清空回收站"),
                            Err(e) => app.set_status(e),
                        }
                        app.render();
                    }
                }
            });
        }
        PendingShellOp::Properties { path } => {
            let ok = show_properties(hwnd, &path);
            APP.with(|cell| {
                if let Ok(mut guard) = cell.try_borrow_mut() {
                    if let Some(app) = guard.as_mut() {
                        app.modal_op_in_flight = false;
                        if !app.window_alive.load(AtomicOrdering::Acquire) || app.standby {
                            return;
                        }
                        if !ok {
                            app.set_status("无法打开属性对话框");
                            app.render();
                        }
                    }
                }
            });
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        wndproc_inner(hwnd, msg, wp, lp)
    }))
    .unwrap_or(LRESULT(0))
}

unsafe fn wndproc_inner(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_CLOSE {
        let _ = DestroyWindow(hwnd);
        return LRESULT(0);
    }
    if msg == WM_DESTROY {
        APP.with(|cell| {
            if let Ok(mut guard) = cell.try_borrow_mut() {
                if let Some(app) = guard.as_mut() {
                    app.window_alive.store(false, AtomicOrdering::Release);
                    app.backdrop_gen.fetch_add(1, AtomicOrdering::AcqRel);
                    app.backdrop_dirty = false;
                    app.archive_gen.fetch_add(1, AtomicOrdering::AcqRel);
                    app.watcher = None;
                    for tab in &mut app.tabs {
                        tab.invalidate_reload();
                        tab.reload_dirty = false;
                        tab.reload_dirty_refresh_drives = false;
                    }
                }
            }
        });
        let _ = windows::Win32::UI::WindowsAndMessaging::RemovePropW(hwnd, macdock_ipc::pipe::EXPLORER_RECYCLE_BIN);
        PostQuitMessage(0);
        return LRESULT(0);
    }
    if msg == WM_NCCALCSIZE && wp.0 != 0 {
        if IsZoomed(hwnd).as_bool() {
            let params = lp.0 as *mut NCCALCSIZE_PARAMS;
            if !params.is_null() {
                let dpi = GetDpiForWindow(hwnd);
                let dpi = if dpi == 0 { 96 } else { dpi };
                let cx = GetSystemMetricsForDpi(SM_CXFRAME, dpi);
                let cy = GetSystemMetricsForDpi(SM_CYFRAME, dpi);
                let pad = GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
                inset_maximized_client_rect(&mut (*params).rgrc[0], cx, cy, pad);
            }
        }
        return LRESULT(0);
    }
    if msg == WM_NCHITTEST {
        let sx = (lp.0 & 0xFFFF) as i16 as i32;
        let sy = ((lp.0 >> 16) & 0xFFFF) as i16 as i32;
        let res = APP.with(|c| {
            c.try_borrow()
                .ok()
                .and_then(|g| g.as_ref().map(|a| a.hit_test_nc(sx, sy)))
        });
        if let Some(code) = res {
            return LRESULT(code);
        }
    }
    if msg == WM_GETMINMAXINFO {
        let mmi = lp.0 as *mut MINMAXINFO;
        if !mmi.is_null() {
            (*mmi).ptMinTrackSize.x = 760;
            (*mmi).ptMinTrackSize.y = 480;
        }
        return LRESULT(0);
    }

    if msg == WM_SYSCHAR && is_handled_syschar(wp.0) {
        return LRESULT(0);
    }

    let mut handled_result: Option<LRESULT> = None;
    let mut pending_vis: Option<PendingVisibility> = None;
    let mut pending_op: Option<PendingShellOp> = None;

    APP.with(|cell| {
        let Ok(mut guard) = cell.try_borrow_mut() else {
            return;
        };
        let Some(app) = guard.as_mut() else { return };
        match msg {
            WM_MOVE => {
                // Live wallpaper-backed refraction without self-capture mud!
                app.ensure_backdrop(false);
                app.render();
            }
            WM_SIZE => {
                let w = (lp.0 & 0xFFFF) as u32;
                let h = ((lp.0 >> 16) & 0xFFFF) as u32;
                if w > 0 && h > 0 {
                    app.dismiss_ctx_menu();
                    app.width = w;
                    app.height = h;
                    if !app.standby {
                        let _ = app.surface.resize(w, h);
                        app.ensure_backdrop(false);
                        app.render();
                    }
                }
            }
            WM_EXITSIZEMOVE => {
                app.ensure_backdrop(false);
                app.render();
            }
            WM_DPICHANGED => {
                app.ensure_backdrop(true);
                app.render();
            }
            WM_MOUSEMOVE => {
                let (x, y) = lparam_xy(lp);
                app.on_mouse_move(x, y);
            }
            WM_MOUSELEAVE => {
                app.tracking_mouse = false;
                app.hover_hit = None;
                app.hover_row = None;
                app.render();
            }
            WM_LBUTTONDOWN => {
                let (x, y) = lparam_xy(lp);
                app.on_lbutton_down(x, y);
            }
            WM_LBUTTONUP => {
                let (x, y) = lparam_xy(lp);
                app.on_lbutton_up(x, y);
            }
            WM_DROPFILES => {
                let hdrop = HDROP(wp.0 as *mut _);
                app.on_drop_files(hdrop);
            }
            WM_LBUTTONDBLCLK => {
                let (x, y) = lparam_xy(lp);
                app.on_lbutton_dblclk(x, y);
            }
            WM_MBUTTONUP => {
                let (x, y) = lparam_xy(lp);
                app.on_mbutton_up(x, y);
            }
            WM_RBUTTONUP => {
                let (x, y) = lparam_xy(lp);
                app.on_rbutton_up(x, y);
            }
            WM_CANCELMODE => {
                let changed = app.cancel_mouse_capture(true)
                    || app.ctx_menu.is_some()
                    || app.danger_confirm.is_some();
                app.dismiss_ctx_menu();
                app.disarm_confirm();
                if changed {
                    app.render();
                }
                handled_result = Some(LRESULT(0));
            }
            WM_CAPTURECHANGED => {
                if app.cancel_mouse_capture(false) {
                    app.render();
                }
                handled_result = Some(LRESULT(0));
            }
            WM_KILLFOCUS | WM_ACTIVATE if msg == WM_KILLFOCUS || (wp.0 & 0xFFFF) as u32 == WA_INACTIVE => {
                let had_modal_ui = app.ctx_menu.is_some() || app.danger_confirm.is_some();
                let had_capture = app.cancel_mouse_capture(true);
                if had_capture || had_modal_ui {
                    app.dismiss_ctx_menu();
                    app.disarm_confirm();
                    app.render();
                }
            }
            WM_MOUSEWHEEL => {
                if app.ctx_menu.is_some() {
                    app.dismiss_ctx_menu();
                    app.render();
                } else {
                    let delta = ((wp.0 >> 16) & 0xFFFF) as i16 as f32;
                    let mult = if app.density == ViewDensity::Grid { 1.0 } else { 3.0 };
                    app.viewport.scroll_by(-delta / 120.0 * app.viewport.row_height * mult);
                    app.tab_mut().scroll_y = app.viewport.scroll_y;
                    app.update_drag_target();
                    app.render();
                }
            }
            WM_CHAR => {
                if let Some(ch) = app.utf16_decoder.decode_unit(wp.0 as u16) {
                    app.on_char(ch);
                }
            }
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                let vk = wp.0 as u16;
                let handled = if is_repeated_delete(vk, lp.0) {
                    true
                } else {
                    app.on_keydown(vk)
                };
                if msg == WM_SYSKEYDOWN && handled {
                    handled_result = Some(LRESULT(0));
                }
            }
            WM_IPC_CMD => {
                app.process_ipc_queue();
            }
            WM_FS_CHANGED => {
                if !app.standby {
                    app.refresh_current_on_fs_change();
                    app.render();
                }
            }
            WM_ICON_HYDRATE => {
                app.pending_icon_hydrate = false;
                if !app.standby {
                    app.render();
                }
            }
            WM_BACKDROP_READY => {
                app.apply_ready_backdrop();
                if !app.standby {
                    app.render();
                }
            }
            WM_TAB_RELOAD_DONE => {
                if app.apply_ready_reloads() && !app.standby {
                    app.render();
                }
            }
            WM_ARCHIVE_DONE => {
                if app.apply_ready_archive_ops() && !app.standby {
                    app.render();
                }
            }
            WM_TIMER if wp.0 == TIMER_CONFIRM_RESET => {
                app.disarm_confirm();
                app.render();
            }
            _ => {}
        }
        pending_vis = app.pending_visibility.take();
        if let Some(op) = app.pending_shell_op.take() {
            app.modal_op_in_flight = true;
            pending_op = Some(op);
        }
    });

    if let Some(vis) = pending_vis {
        apply_window_visibility(hwnd, vis);
    }
    if let Some(op) = pending_op {
        run_deferred_shell_op(hwnd, op);
    }
    if let Some(res) = handled_result {
        return res;
    }

    DefWindowProcW(hwnd, msg, wp, lp)
}

fn create_main_window(visible: bool) -> windows::core::Result<HWND> {
    let disp = Display::primary();
    let w = (1080.0 * disp.scale).round() as i32;
    let h = (680.0 * disp.scale).round() as i32;
    let x = disp.rect.left + (disp.width_px() - w) / 2;
    let y = disp.rect.top + (disp.height_px() - h) / 2;

    unsafe {
        let hinst = GetModuleHandleW(None)?;
        // MAKEINTRESOURCEW(1): integer resource ID 1 (do NOT use ptr::dangling::<u16>() which is 2).
        let app_icon = LoadIconW(hinst, PCWSTR(std::ptr::without_provenance::<u16>(1))).unwrap_or_default();
        let cls = w!("MacExplorerGlassWnd");
        let wc = WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            hIcon: app_icon,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: cls,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP,
            cls,
            w!("MacExplorer"),
            WS_POPUP | WS_THICKFRAME | WS_MINIMIZEBOX | WS_MAXIMIZEBOX | WS_SYSMENU | WS_CLIPCHILDREN,
            x,
            y,
            w,
            h,
            HWND::default(),
            HMENU::default(),
            hinst,
            None,
        )?;
        if !app_icon.0.is_null() {
            let _ = SendMessageW(hwnd, WM_SETICON, WPARAM(ICON_BIG as usize), LPARAM(app_icon.0 as isize));
            let _ = SendMessageW(hwnd, WM_SETICON, WPARAM(ICON_SMALL as usize), LPARAM(app_icon.0 as isize));
        }
        let corner = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const _ as *const _,
            std::mem::size_of_val(&corner) as u32,
        );
        let no_border = DWMWA_COLOR_NONE;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            &no_border as *const _ as *const _,
            std::mem::size_of_val(&no_border) as u32,
        );
        DragAcceptFiles(hwnd, true);
        if visible {
            let _ = windows::Win32::UI::WindowsAndMessaging::SetPropW(
                hwnd,
                macdock_ipc::pipe::EXPLORER_RECYCLE_BIN,
                windows::Win32::Foundation::HANDLE(hwnd.0),
            );
        }
        Ok(hwnd)
    }
}

fn run_smoke_test() -> i32 {
    // Declare _com BEFORE _app_cleanup so reverse drop order guarantees ExplorerApp
    // and SHARED_GPU D3D11/DXGI/DirectComposition COM interfaces release before CoUninitialize().
    let _com = ComGuard::init_sta();
    let _app_cleanup = AppTlsCleanupGuard;
    struct HwndGuard(HWND);
    impl Drop for HwndGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = DestroyWindow(self.0);
            }
        }
    }
    let res = (|| -> Result<(), String> {
        let hwnd = create_main_window(false).map_err(|e| format!("create_main_window: {e}"))?;
        let _hwnd_guard = HwndGuard(hwnd);
        let mut app = ExplorerApp::new(hwnd, Location::ThisPc, true, false)
            .map_err(|e| format!("ExplorerApp::new: {e}"))?;

        let drive_count = app.drives.len();
        if drive_count == 0 {
            return Err("enumerate_drives returned 0 drives".into());
        }
        // Render "此电脑" view through macdock-glass
        app.render();

        // Navigate to a real local directory (%USERPROFILE%) and render virtualized file list
        let home = std::env::var("USERPROFILE").unwrap_or_else(|_| r"C:\".to_string());
        let home_loc = resolve_user_location(&home).unwrap_or_else(|| Location::Dir(PathBuf::from(&home)));
        app.open_new_tab(home_loc);
        app.render();
        let entry_count = app.tab().entries.len();
        if entry_count == 0 {
            return Err(format!("enumerate_dir({home}) returned 0 entries"));
        }

        // Exercise compact density + thumbnail grid density + sort toggle render paths
        app.density = ViewDensity::Compact;
        app.tab_mut().sort_key = SortKey::Size;
        app.tab_mut().sort_desc = true;
        let sh = app.show_hidden;
        app.tab_mut().rebuild_filter(sh);
        app.render();

        app.density = ViewDensity::Grid;
        app.render();

        println!("SMOKE_OK macexplorer drives={drive_count} entries={entry_count}");

        // Drop ExplorerApp (all DirectWrite/D3D11/WIC/Shell COM interfaces) before _hwnd_guard and _com.
        drop(app);
        Ok(())
    })();
    match res {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("SMOKE_FAIL: {e}");
            1
        }
    }
}

/// Sanitizes a Windows Shell / CLI path argument before IPC dispatch or location resolution.
///
/// When Windows Shell invokes `"MacExplorer.exe" "%1"` on a drive root (e.g. `C:\`),
/// `%1` expands to `C:\`, yielding `"C:\"`. The MSVCRT / Rust argument parser treats `\"`
/// as an escaped literal double-quote, delivering `C:"` (or `<path>"` for paths ending in `\`).
/// Normalizes drive-root escapes (`C:"` / `C:\"` -> `C:\`) and strips stray unmatched trailing
/// double-quotes without weakening UNC or device-path guards.
fn sanitize_cli_path_arg(raw: &str) -> String {
    let mut s = raw.trim();
    if let Some(inner) = s.strip_prefix('"').and_then(|rest| rest.strip_suffix('"')) {
        s = inner.trim();
    }

    let mut chars = s.chars();
    if let (Some(drive), Some(':')) = (chars.next(), chars.next()) {
        if drive.is_ascii_alphabetic() {
            let tail = chars.as_str();
            if !tail.is_empty()
                && tail.chars().all(|c| c == '\\' || c == '/' || c == '"')
                && tail.contains('"')
            {
                return format!("{drive}:\\");
            }
        }
    }

    if let Some(stripped) = s.strip_suffix('"') {
        if !stripped.contains('"') {
            return stripped.to_string();
        }
    }

    s.to_string()
}

/// Restrict process-wide DLL search order to `%SystemRoot%\System32` and remove CWD from the
/// legacy `LoadLibrary` search path. `MacExplorer.exe` is a standalone pure-Rust binary with
/// zero sibling DLLs, so this prevents DLL sideloading from CWD or browsed directories when
/// Shell/COM/WIC/D3D11 delay-load system DLLs.
fn harden_dll_search_path() {
    unsafe {
        let _ = SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
        let _ = SetDllDirectoryW(w!(""));
    }
}

fn main() {
    harden_dll_search_path();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--smoke-test") {
        std::process::exit(run_smoke_test());
    }

    let req_standby = args.iter().any(|a| a.eq_ignore_ascii_case("--standby"));
    let req_recycle_bin = args.iter().any(|a| a.eq_ignore_ascii_case("--recycle-bin"));
    let req_new_tab = args.iter().any(|a| a == "--new-tab");
    let raw_path = args
        .iter()
        .find(|a| !a.starts_with("--"))
        .map(|a| sanitize_cli_path_arg(a))
        .filter(|p| !p.is_empty());

    // Single-instance check: if MacExplorer is already open (or warm in standby), wake via IPC in <5ms.
    let ipc_cmd = if req_standby {
        IpcCommand::Ping
    } else if req_recycle_bin {
        if macdock_ipc::pipe::running_explorer_supports_recycle_bin() == Some(false) {
            open_recycle_bin();
            return;
        }
        IpcCommand::OpenRecycleBin { new_tab: true }
    } else if let Some(ref p) = raw_path {
        IpcCommand::OpenPath {
            path: p.clone(),
            new_tab: true,
        }
    } else if req_new_tab {
        IpcCommand::OpenPath {
            path: String::new(),
            new_tab: true,
        }
    } else {
        IpcCommand::Activate
    };
    if try_send(&pipe_path("MacExplorer"), &ipc_cmd, 120).is_ok() {
        return;
    }

    let initial_loc = if req_standby {
        Location::ThisPc
    } else if req_recycle_bin {
        Location::RecycleBin
    } else {
        raw_path
            .as_deref()
            .and_then(resolve_user_location)
            .unwrap_or(Location::ThisPc)
    };

    // Declare _com BEFORE _app_cleanup so reverse drop order guarantees ExplorerApp
    // (DirectWrite/D3D11/WIC/Shell COM interfaces) is always dropped before CoUninitialize().
    let _com = ComGuard::init_sta();
    let _app_cleanup = AppTlsCleanupGuard;

    // Create window hidden first so DComp commits frame 1 before ShowWindow (zero ghost frame).
    let Ok(hwnd) = create_main_window(true) else {
        return;
    };
    let Ok(mut app) = ExplorerApp::new(hwnd, initial_loc, false, req_standby) else {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        return;
    };
    if req_standby {
        app.enter_standby();
    } else {
        app.render();
    }
    let initial_vis = if req_standby {
        app.pending_visibility.take().or(Some(PendingVisibility::Hide))
    } else {
        Some(PendingVisibility::ShowForeground)
    };

    // Publish APP before applying initial ShowWindow/SetForegroundWindow so startup
    // WM_SHOWWINDOW / WM_ACTIVATE / WM_SIZE messages are never dropped.
    APP.with(|cell| {
        *cell.borrow_mut() = Some(app);
    });
    if let Some(vis) = initial_vis {
        unsafe {
            apply_window_visibility(hwnd, vis);
        }
    }

    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // Explicitly clear APP before _com drops (also guarded by _app_cleanup on any early return).
    clear_thread_local_app();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delete_repeat_does_not_count_as_a_new_confirmation() {
        assert!(!is_repeated_delete(VK_DELETE.0, 1));
        assert!(is_repeated_delete(VK_DELETE.0, (1 << 30) | 1));
        assert!(!is_repeated_delete(VK_DOWN.0, (1 << 30) | 1));
    }

    #[test]
    fn selection_deferral_and_status_follow_the_current_view() {
        let mut tab = ExplorerTab::new_unloaded(1, Location::ThisPc);
        tab.location = Location::Dir(PathBuf::from(r"C:\sample"));
        for name in ["one.txt", "two.txt"] {
            tab.entries.push(FsEntry {
                name: name.into(),
                path: Path::new(r"C:\sample").join(name),
                is_dir: false,
                is_hidden: false,
                size: 32,
                modified_filetime: 0,
                modified_str: String::new(),
                type_label: String::new(),
                icon_glyph: "",
                icon_accent: [0; 3],
            });
            tab.selection_mut().insert(name.into());
        }
        tab.rebuild_filter(false);
        assert!(tab.defer_selection_for_drag(0, false, false));
        assert!(!tab.defer_selection_for_drag(0, true, false));
        assert_eq!(tab.selection_totals(), (2, 64));
        tab.selection_mut().remove("one.txt");
        assert_eq!(tab.selection_totals(), (1, 32));
        tab.entries[1].size = 80;
        tab.rebuild_filter(false);
        assert_eq!(tab.selection_totals(), (1, 80));
        tab.selection_mut().insert("one.txt".into());
        tab.location = Location::ZipArchive(PathBuf::from("sample.zip"));
        assert!(!tab.defer_selection_for_drag(0, false, false));
        tab.location = Location::RecycleBin;
        let keys = tab.entries.iter().map(|e| tab.selection_key_for(e)).collect();
        *tab.selection_mut() = keys;
        assert!(!tab.defer_selection_for_drag(0, false, false));
        tab.search = "one".into();
        tab.rebuild_filter(false);
        assert_eq!(tab.selection_totals(), (1, 32));
    }

    #[test]
    fn maximized_nccalcsize_inset_aligns_client_rect_with_work_area() {
        // 100% DPI: SM_CXFRAME=4, SM_CYFRAME=4, SM_CXPADDEDBORDER=4 -> 8px inset on each edge
        let mut r_100 = RECT {
            left: -8,
            top: -8,
            right: 1928,
            bottom: 1048,
        };
        inset_maximized_client_rect(&mut r_100, 4, 4, 4);
        assert_eq!(r_100.left, 0);
        assert_eq!(r_100.top, 0);
        assert_eq!(r_100.right, 1920);
        assert_eq!(r_100.bottom, 1040);

        // 150% DPI: SM_CXFRAME=6, SM_CYFRAME=6, SM_CXPADDEDBORDER=6 -> 12px inset on each edge
        let mut r_150 = RECT {
            left: -12,
            top: -12,
            right: 2572,
            bottom: 1392,
        };
        inset_maximized_client_rect(&mut r_150, 6, 6, 6);
        assert_eq!(r_150.left, 0);
        assert_eq!(r_150.top, 0);
        assert_eq!(r_150.right, 2560);
        assert_eq!(r_150.bottom, 1380);
    }

    #[test]
    fn sanitize_cli_path_arg_fixes_drive_root_and_trailing_backslash_escapes_without_bypassing_unc_guard() {
        assert_eq!(sanitize_cli_path_arg(r#"C:""#), r"C:\");
        assert_eq!(sanitize_cli_path_arg(r#"d:""#), r"d:\");
        assert_eq!(sanitize_cli_path_arg(r#"  D:\""#), r"D:\");
        assert_eq!(sanitize_cli_path_arg(r#""C:\""#), r"C:\");
        assert_eq!(sanitize_cli_path_arg(r"C:\"), r"C:\");
        assert_eq!(sanitize_cli_path_arg(r"C:\Users\Demo"), r"C:\Users\Demo");
        assert_eq!(
            sanitize_cli_path_arg(r#"C:\Program Files\App""#),
            r"C:\Program Files\App"
        );
        assert_eq!(sanitize_cli_path_arg("   "), "");

        // End-to-end check: sanitized C:" resolves to drive root C:\ on Windows
        assert_eq!(
            resolve_user_location(&sanitize_cli_path_arg(r#"C:""#)),
            Some(Location::Dir(PathBuf::from(r"C:\")))
        );

        // UNC and Win32/NT device paths must remain rejected even with stray trailing quotes
        for bad in [
            r"\\server\share",
            r#"\\server\share""#,
            r"//server/share",
            r#"//server/share""#,
            r"\\?\C:\",
            r#"\\?\C:\""#,
            r"\??\C:\",
        ] {
            let cleaned = sanitize_cli_path_arg(bad);
            assert_eq!(
                resolve_user_location(&cleaned),
                None,
                "UNC/device path {bad:?} (cleaned: {cleaned:?}) must still be rejected"
            );
        }
    }

    #[test]
    fn grid_layout_metrics_and_hit_testing_handle_columns_gaps_and_scrolling() {
        // 800px wide at 1.0 DPI -> pad_x=6, usable=788, min_cell_w=112, gap=8 -> (788+8)/(112+8) = 6 cols
        let m = compute_grid_metrics(800.0, 1.0, 14);
        assert_eq!(m.cols, 6);
        assert_eq!(m.total_rows, 3);
        assert!(m.cell_w >= 112.0);
        assert_eq!(m.cell_h, 116.0);
        assert_eq!(m.row_stride, 124.0);

        // Hit-test item 0 center
        let r0 = m.item_rect(0.0, 0.0, 0.0, 0);
        assert_eq!(m.hit_test(r0.x + r0.w * 0.5, r0.y + r0.h * 0.5, 0.0), Some(0));

        // Hit-test item 7 (row 1, col 1)
        let r7 = m.item_rect(0.0, 0.0, 0.0, 7);
        assert_eq!(m.hit_test(r7.x + 10.0, r7.y + 10.0, 0.0), Some(7));

        // Hit-test inside horizontal gap between col 0 and col 1 returns None
        assert_eq!(m.hit_test(r0.x + r0.w + 3.0, r0.y + 20.0, 0.0), None);

        // Hit-test inside vertical gap between row 0 and row 1 returns None
        assert_eq!(m.hit_test(r0.x + 20.0, r0.y + r0.h + 3.0, 0.0), None);

        // Hit-test past last item (row 2, col 2 -> idx 14 >= 14) returns None
        let r14 = m.item_rect(0.0, 0.0, 0.0, 14);
        assert_eq!(m.hit_test(r14.x + 10.0, r14.y + 10.0, 0.0), None);

        // Scrolled down by 1 row: local y=20 hits row 1 col 0 (item 6)
        assert_eq!(m.hit_test(r0.x + 20.0, 20.0, m.row_stride), Some(6));

        // Narrow viewport still has >= 1 column
        let narrow = compute_grid_metrics(80.0, 1.0, 5);
        assert_eq!(narrow.cols, 1);
        assert_eq!(narrow.total_rows, 5);

        // Two-line filename wrapping
        assert_eq!(wrap_filename_two_lines("short.png", 14), ("short.png".to_string(), None));
        let (l1, l2) = wrap_filename_two_lines("very_long_screenshot_2026_final.png", 12);
        assert_eq!(l1.chars().count(), 12);
        assert!(l2.is_some());
    }

    #[test]
    fn backdrop_generation_and_standby_gate_rejects_stale_results() {
        assert!(should_accept_backdrop(false, 2, 2, 100, 100, 1.5, 1.5));
        // Reject when window entered standby before worker finished
        assert!(!should_accept_backdrop(true, 2, 2, 100, 100, 1.5, 1.5));
        // Reject stale generation from an older capture thread
        assert!(!should_accept_backdrop(false, 1, 2, 100, 100, 1.5, 1.5));
        // Reject monitor or DPI mismatch
        assert!(!should_accept_backdrop(false, 2, 2, 101, 100, 1.5, 1.5));
        assert!(!should_accept_backdrop(false, 2, 2, 100, 100, 1.25, 1.5));
    }

    #[test]
    fn generation_token_gates_reject_stale_reload_and_archive_results() {
        let dir_a = Location::Dir(PathBuf::from(r"C:\Alpha"));
        let dir_b = Location::Dir(PathBuf::from(r"C:\Beta"));

        // Matching generation, location, and active state is accepted
        assert!(should_accept_tab_reload(false, 3, 3, &dir_a, &dir_a));
        // Standby rejects even matching generation & location
        assert!(!should_accept_tab_reload(true, 3, 3, &dir_a, &dir_a));
        // Stale generation (after navigation/refresh/standby bump) is rejected
        assert!(!should_accept_tab_reload(false, 2, 3, &dir_a, &dir_a));
        // Location mismatch is rejected
        assert!(!should_accept_tab_reload(false, 3, 3, &dir_a, &dir_b));

        // Archive completion gate
        assert!(should_accept_archive_op(false, 5, 5));
        assert!(!should_accept_archive_op(true, 5, 5));
        assert!(!should_accept_archive_op(false, 4, 5));

        // Tab invalidation bumps reload_gen monotonically and applies pending_select_name on fresh payload
        let mut tab = ExplorerTab::new_unloaded(7, dir_a.clone());
        let g1 = tab.invalidate_reload();
        let g2 = tab.invalidate_reload();
        assert_eq!(g1, 1);
        assert_eq!(g2, 2);
        assert!(!should_accept_tab_reload(
            false,
            g1,
            tab.reload_gen.load(AtomicOrdering::Acquire),
            &dir_a,
            &tab.location
        ));

        tab.loading = true;
        tab.pending_select_name = Some("archive.zip".to_string());
        tab.apply_payload(
            TabReloadPayload {
                entries: vec![FsEntry {
                    name: "archive.zip".into(),
                    path: PathBuf::from(r"C:\Alpha\archive.zip"),
                    is_dir: false,
                    is_hidden: false,
                    size: 1024,
                    modified_filetime: 0,
                    modified_str: String::new(),
                    type_label: "ZIP 压缩包".into(),
                    icon_glyph: "",
                    icon_accent: [0; 3],
                }],
                recycle_entries: Vec::new(),
                recycle_summary: (0, 0),
                archive_bytes: 0,
                load_error: None,
                drives: None,
            },
            false,
        );
        assert!(!tab.loading);
        assert!(tab.pending_select_name.is_none());
        assert_eq!(tab.filtered.len(), 1);
        assert!(tab.selected_names.contains("archive.zip"));
    }

    #[test]
    fn drop_dir_validation_uses_component_prefix_and_blocks_unc_or_self() {
        let cur = Path::new(r"C:\Workspace");
        let dragged = vec![PathBuf::from(r"C:\Workspace\Foo")];

        // Sibling with shared string prefix ("FooBar") IS a valid drop target
        assert!(is_valid_drop_dir_paths(
            Path::new(r"C:\Workspace\FooBar"),
            Some(cur),
            &dragged,
            true
        ));
        // Dropping into self or descendant (including mixed slashes) is blocked
        assert!(!is_valid_drop_dir_paths(
            Path::new(r"C:\Workspace\Foo"),
            Some(cur),
            &dragged,
            true
        ));
        assert!(!is_valid_drop_dir_paths(
            Path::new("c:/workspace/foo/sub"),
            Some(cur),
            &dragged,
            true
        ));
        // Dropping into current directory is blocked when allow_current_dir == false
        assert!(!is_valid_drop_dir_paths(cur, Some(cur), &dragged, false));
        // UNC and control-char paths are always blocked
        assert!(!is_valid_drop_dir_paths(
            Path::new(r"\\evil\share"),
            Some(cur),
            &dragged,
            true
        ));
        assert!(!is_valid_drop_dir_paths(
            Path::new("C:\\Bad\nDir"),
            Some(cur),
            &dragged,
            true
        ));
    }

    #[test]
    fn handled_syschar_consumes_alt_d_without_blocking_alt_space() {
        assert!(is_handled_syschar('d' as usize));
        assert!(is_handled_syschar('D' as usize));
        assert!(!is_handled_syschar(' ' as usize));
        assert!(!is_handled_syschar('f' as usize));
    }

    #[test]
    fn async_reload_race_standby_guard_and_stale_selection_clamping() {
        // Standby is refused while modal shell op, queued shell op, or archive op is active
        assert!(can_enter_standby(false, false, false));
        assert!(!can_enter_standby(true, false, false));
        assert!(!can_enter_standby(false, true, false));
        assert!(!can_enter_standby(false, false, true));

        // DirWatcher burst coalescing against in-flight reload
        assert_eq!(decide_fs_change_reload(false, false), FsChangeReloadAction::Ignore);
        assert_eq!(decide_fs_change_reload(false, true), FsChangeReloadAction::Ignore);
        assert_eq!(decide_fs_change_reload(true, true), FsChangeReloadAction::DeferDirty);
        assert_eq!(decide_fs_change_reload(true, false), FsChangeReloadAction::StartNow);

        // Hover row clamping when filtered list shrinks or empties
        assert_eq!(clamp_hover_row(Some(0), 0), None);
        assert_eq!(clamp_hover_row(Some(5), 3), None);
        assert_eq!(clamp_hover_row(Some(2), 3), Some(2));
        assert_eq!(clamp_hover_row(None, 3), None);

        // Async reload shrinking entry list clamps selected_names, cursor_row, anchor_row, and scroll_y
        let dir = Location::Dir(PathBuf::from(r"C:\Alpha"));
        let make_entry = |name: &str| FsEntry {
            name: name.into(),
            path: PathBuf::from(format!(r"C:\Alpha\{name}")),
            is_dir: false,
            is_hidden: false,
            size: 100,
            modified_filetime: 0,
            modified_str: String::new(),
            type_label: "文件".into(),
            icon_glyph: "",
            icon_accent: [0; 3],
        };
        let mut tab = ExplorerTab::new_unloaded(11, dir);
        tab.apply_payload(
            TabReloadPayload {
                entries: vec![make_entry("a.txt"), make_entry("b.txt"), make_entry("c.txt"), make_entry("d.txt")],
                recycle_entries: Vec::new(),
                recycle_summary: (0, 0),
                archive_bytes: 0,
                load_error: None,
                drives: None,
            },
            false,
        );
        tab.selection_mut().insert("a.txt".into());
        tab.selection_mut().insert("d.txt".into());
        tab.anchor_row = Some(3);
        tab.cursor_row = Some(3);
        tab.scroll_y = 120.0;

        // Shrink list from 4 entries to 1 entry ("a.txt")
        tab.apply_payload(
            TabReloadPayload {
                entries: vec![make_entry("a.txt")],
                recycle_entries: Vec::new(),
                recycle_summary: (0, 0),
                archive_bytes: 0,
                load_error: None,
                drives: None,
            },
            false,
        );
        assert_eq!(tab.filtered.len(), 1);
        assert!(tab.selected_names.contains("a.txt"));
        assert!(!tab.selected_names.contains("d.txt"));
        assert_eq!(tab.cursor_row, Some(0));
        assert_eq!(tab.anchor_row, Some(0));

        // Rename cancellation check: existing path kept, vanished path cancelled
        assert!(!should_cancel_rename_after_reload(Path::new(r"C:\Alpha\a.txt"), &tab.entries));
        assert!(should_cancel_rename_after_reload(Path::new(r"C:\Alpha\d.txt"), &tab.entries));

        // Empty list clears cursor_row, anchor_row, selected_names, and scroll_y
        tab.apply_payload(
            TabReloadPayload {
                entries: Vec::new(),
                recycle_entries: Vec::new(),
                recycle_summary: (0, 0),
                archive_bytes: 0,
                load_error: None,
                drives: None,
            },
            false,
        );
        assert!(tab.selected_names.is_empty());
        assert_eq!(tab.cursor_row, None);
        assert_eq!(tab.anchor_row, None);
        assert_eq!(tab.scroll_y, 0.0);
    }

    #[test]
    fn rename_stem_selection_handles_unicode_dots_emoji_and_dotfiles() {
        // Multi-byte Chinese + emoji + multiple dots: select stem before last '.'
        let name = "年度报告🎉.最终.v2.pdf";
        let end = rename_stem_end_byte(name, false);
        assert_eq!(name.get(..end), Some("年度报告🎉.最终.v2"));
        assert_eq!(name.get(end..), Some(".pdf"));

        // Directories select full name even with dots
        let dir_name = "发布.v1.0.测试";
        assert_eq!(rename_stem_end_byte(dir_name, true), dir_name.len());

        // Dotfiles (.gitignore, .env) select full name
        assert_eq!(rename_stem_end_byte(".gitignore", false), ".gitignore".len());
        assert_eq!(rename_stem_end_byte(".中文配置", false), ".中文配置".len());

        // Trailing dot or extensionless file selects full name
        assert_eq!(rename_stem_end_byte("草稿.", false), "草稿.".len());
        assert_eq!(rename_stem_end_byte("无扩展名🚀", false), "无扩展名🚀".len());
        assert_eq!(rename_stem_end_byte("", false), 0);
    }

    #[test]
    fn text_input_unicode_caret_backspace_delete_and_clipboard_ops() {
        // Inline rename starts with stem selected; typing replaces stem and preserves extension
        let mut ren = TextInputState::new_rename("文档🎉.v1.txt".to_string(), false, RENAME_MAX_CHARS);
        assert_eq!(ren.selected_text(), Some("文档🎉.v1"));
        assert!(ren.insert_str("新报告🚀"));
        assert_eq!(ren.buf, "新报告🚀.txt");
        assert_eq!(ren.selected_text(), None);

        // Move left across multi-byte emoji and Chinese chars without panicking
        ren.move_left(false); // before 🚀
        assert!(ren.delete_forward()); // deletes 🚀
        assert_eq!(ren.buf, "新报告.txt");
        assert!(ren.backspace()); // deletes 告
        assert_eq!(ren.buf, "新报.txt");

        // Shift+Right selection across multi-byte + ASCII boundary, then copy/cut/paste
        ren.move_home(false);
        ren.move_right(true); // select 新
        ren.move_right(true); // select 新报
        assert_eq!(ren.selected_text(), Some("新报"));
        assert_eq!(ren.copy_text(), "新报");
        assert_eq!(ren.cut_text(), Some("新报".to_string()));
        assert_eq!(ren.buf, ".txt");

        // Ctrl+A then paste multi-byte string with control chars stripped
        ren.select_all();
        assert_eq!(ren.selected_text(), Some(".txt"));
        assert!(ren.insert_str("项目\r\n方案🎯.docx"));
        assert_eq!(ren.buf, "项目方案🎯.docx");

        // Address bar select-all + display_with_caret never panics on narrow char budgets
        let mut addr = TextInputState::new_select_all(r"C:\用户\中文路径🎉\文档".to_string(), ADDRESS_BAR_MAX_CHARS);
        assert_eq!(addr.selected_text(), Some(r"C:\用户\中文路径🎉\文档"));
        addr.move_end(false);
        addr.move_left(false);
        addr.move_left(false);
        let disp = addr.display_with_caret(8);
        assert!(disp.contains('|'));

        // Defensive clamp on corrupted mid-char byte offsets never panics
        addr.caret = 1; // valid ASCII
        addr.buf = "🎉中文".to_string();
        addr.caret = 2; // inside 4-byte 🎉
        addr.selection_anchor = Some(5); // inside 3-byte 中
        addr.clamp_boundaries();
        assert!(addr.buf.is_char_boundary(addr.caret));
        assert!(addr.backspace() || addr.delete_forward());
    }

    #[test]
    fn utf16_surrogate_decoder_combines_emoji_pairs_and_ignores_lone_surrogates() {
        let mut dec = Utf16SurrogateDecoder::default();
        // 🎉 = U+1F389 -> UTF-16: 0xD83C, 0xDF89
        assert_eq!(dec.decode_unit(0xD83C), None);
        assert_eq!(dec.decode_unit(0xDF89), Some('🎉'));

        // Lone low surrogate is ignored
        assert_eq!(dec.decode_unit(0xDF89), None);

        // High surrogate followed by BMP char drops stale high and returns BMP char
        assert_eq!(dec.decode_unit(0xD83D), None);
        assert_eq!(dec.decode_unit('中' as u16), Some('中'));

        // Consecutive high surrogates followed by low surrogate uses the latest high surrogate
        // 🚀 = U+1F680 -> UTF-16: 0xD83D, 0xDE80
        assert_eq!(dec.decode_unit(0xD83C), None);
        assert_eq!(dec.decode_unit(0xD83D), None);
        assert_eq!(dec.decode_unit(0xDE80), Some('🚀'));
    }

    #[test]
    fn sanitize_cli_path_arg_handles_unicode_and_drive_quotes_without_panicking() {
        assert_eq!(sanitize_cli_path_arg(r#""C:\""#), r"C:\");
        assert_eq!(sanitize_cli_path_arg(r#"C:""#), r"C:\");
        assert_eq!(sanitize_cli_path_arg(r#""C:\中文🎉\目录""#), r"C:\中文🎉\目录");
        assert_eq!(sanitize_cli_path_arg(r#"""#), "");
        assert_eq!(sanitize_cli_path_arg("中"), "中");
        assert_eq!(sanitize_cli_path_arg("🎉"), "🎉");
        assert_eq!(sanitize_cli_path_arg(r"C:\测试🎉"), r"C:\测试🎉");
    }

    #[test]
    fn com_uninit_gating_only_allows_s_ok_and_s_false() {
        use windows::Win32::Foundation::{E_INVALIDARG, E_OUTOFMEMORY, RPC_E_CHANGED_MODE};

        assert!(should_uninitialize_com(S_OK));
        assert!(should_uninitialize_com(S_FALSE));
        assert!(!should_uninitialize_com(RPC_E_CHANGED_MODE));
        assert!(!should_uninitialize_com(E_OUTOFMEMORY));
        assert!(!should_uninitialize_com(E_INVALIDARG));
    }

    #[test]
    fn worker_slot_pool_caps_rapid_reload_and_backdrop_concurrency() {
        // Reload concurrency cap (MAX_CONCURRENT_RELOAD_WORKERS = 4)
        let reload_pool = WorkerSlotPool::new(MAX_CONCURRENT_RELOAD_WORKERS);
        let mut held = Vec::new();
        for i in 1..=MAX_CONCURRENT_RELOAD_WORKERS {
            let g = reload_pool.try_acquire().expect("slot available");
            assert_eq!(reload_pool.active_count(), i);
            held.push(g);
        }
        // Rapid navigation / F5 storm beyond cap cannot acquire additional slots
        for _ in 0..32 {
            assert!(reload_pool.try_acquire().is_none());
        }
        assert_eq!(reload_pool.active_count(), MAX_CONCURRENT_RELOAD_WORKERS);

        // Dropping one RAII guard immediately frees a slot for the deferred reload
        held.pop();
        assert_eq!(reload_pool.active_count(), MAX_CONCURRENT_RELOAD_WORKERS - 1);
        let reused = reload_pool.try_acquire().expect("slot reclaimed");
        assert_eq!(reload_pool.active_count(), MAX_CONCURRENT_RELOAD_WORKERS);
        drop(reused);
        drop(held);
        assert_eq!(reload_pool.active_count(), 0);

        // Backdrop concurrency cap (MAX_CONCURRENT_BACKDROP_WORKERS = 2)
        let backdrop_pool = WorkerSlotPool::new(MAX_CONCURRENT_BACKDROP_WORKERS);
        let b1 = backdrop_pool.try_acquire().expect("backdrop slot 1");
        let b2 = backdrop_pool.try_acquire().expect("backdrop slot 2");
        assert!(backdrop_pool.try_acquire().is_none());
        drop(b1);
        assert_eq!(backdrop_pool.active_count(), 1);
        let b3 = backdrop_pool.try_acquire().expect("backdrop slot reclaimed");
        assert_eq!(backdrop_pool.active_count(), 2);
        drop(b2);
        drop(b3);
        assert_eq!(backdrop_pool.active_count(), 0);
    }

    #[test]
    fn lock_recover_returns_inner_data_after_mutex_poison() {
        let m = Arc::new(Mutex::new(vec![1u32, 2u32]));
        let m2 = m.clone();
        let _ = std::thread::Builder::new()
            .name("poison-test".into())
            .spawn(move || {
                let mut g = m2.lock().unwrap();
                g.push(3);
                panic!("intentional poison");
            })
            .expect("spawn poison test")
            .join();
        assert!(m.lock().is_err());
        let recovered = lock_recover(&m);
        assert_eq!(*recovered, vec![1u32, 2u32, 3u32]);
    }
}
