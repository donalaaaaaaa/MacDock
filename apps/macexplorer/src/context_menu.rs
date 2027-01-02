//! In-canvas floating Liquid Glass context menu geometry, clamping, and hit-testing.
//! Pure Rust (zero Win32 dependencies) so layout & interaction invariants are unit-testable everywhere.

use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CtxCmd {
    Open,
    OpenNewTab,
    Copy,
    Cut,
    Paste,
    Rename,
    Delete,
    ExtractZip,
    CompressToZip,
    NewFolder,
    Terminal,
    NativeExplorer,
    Properties,
    Restore,
    RestoreAll,
    PermanentDelete,
    EmptyRecycleBin,
    NativeRecycleBin,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MenuRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl MenuRect {
    pub fn contains(self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CtxMenuItem {
    pub cmd: CtxCmd,
    pub icon: &'static str,
    pub label: &'static str,
    pub shortcut: &'static str,
    pub enabled: bool,
    pub danger: bool,
    pub separator_before: bool,
}

#[derive(Clone, Debug)]
pub struct ContextMenuState {
    pub anchor_x: f32,
    pub anchor_y: f32,
    pub items: Vec<CtxMenuItem>,
}

#[derive(Clone, Debug)]
pub struct ContextMenuLayout {
    pub menu_rect: MenuRect,
    pub scale: f32,
    pub separators: Vec<f32>,
    pub item_rects: Vec<(usize, MenuRect)>,
}

impl ContextMenuLayout {
    pub fn contains(&self, px: f32, py: f32) -> bool {
        self.menu_rect.contains(px, py)
    }

    /// Returns the index and command of the enabled item under `(px, py)`.
    pub fn hit_test(&self, items: &[CtxMenuItem], px: f32, py: f32) -> Option<(usize, CtxCmd)> {
        if !self.contains(px, py) {
            return None;
        }
        for &(idx, r) in &self.item_rects {
            if r.contains(px, py) {
                if let Some(item) = items.get(idx) {
                    if item.enabled {
                        return Some((idx, item.cmd));
                    }
                }
                return None;
            }
        }
        None
    }
}

/// Build the explorer context menu items for either a clicked entry or empty directory space.
pub fn build_explorer_menu_items(
    clicked_is_dir: Option<bool>,
    has_sel: bool,
    has_clip: bool,
    single_zip_selected: bool,
) -> Vec<CtxMenuItem> {
    let mut items = Vec::with_capacity(13);
    if let Some(is_dir) = clicked_is_dir {
        items.push(CtxMenuItem {
            cmd: CtxCmd::Open,
            icon: if is_dir { "\u{E8DA}" } else { "\u{E8A7}" },
            label: if is_dir { "打开文件夹" } else { "打开" },
            shortcut: "Enter",
            enabled: true,
            danger: false,
            separator_before: false,
        });
        if is_dir {
            items.push(CtxMenuItem {
                cmd: CtxCmd::OpenNewTab,
                icon: "\u{E710}",
                label: "在新标签页中打开",
                shortcut: "",
                enabled: true,
                danger: false,
                separator_before: false,
            });
        }
        items.push(CtxMenuItem {
            cmd: CtxCmd::Copy,
            icon: "\u{E8C8}",
            label: "复制",
            shortcut: "Ctrl+C",
            enabled: has_sel,
            danger: false,
            separator_before: true,
        });
        items.push(CtxMenuItem {
            cmd: CtxCmd::Cut,
            icon: "\u{E8C6}",
            label: "剪切",
            shortcut: "Ctrl+X",
            enabled: has_sel,
            danger: false,
            separator_before: false,
        });
        items.push(CtxMenuItem {
            cmd: CtxCmd::Paste,
            icon: "\u{E77F}",
            label: "粘贴",
            shortcut: "Ctrl+V",
            enabled: has_clip,
            danger: false,
            separator_before: false,
        });
        items.push(CtxMenuItem {
            cmd: CtxCmd::Rename,
            icon: "\u{E8AC}",
            label: "重命名",
            shortcut: "F2",
            enabled: has_sel,
            danger: false,
            separator_before: true,
        });
        items.push(CtxMenuItem {
            cmd: CtxCmd::Delete,
            icon: "\u{E74D}",
            label: "删除到回收站",
            shortcut: "Del",
            enabled: has_sel,
            danger: true,
            separator_before: false,
        });
        if single_zip_selected {
            items.push(CtxMenuItem {
                cmd: CtxCmd::ExtractZip,
                icon: "\u{E896}",
                label: "解压到文件夹",
                shortcut: "",
                enabled: true,
                danger: false,
                separator_before: true,
            });
        }
        if has_sel {
            items.push(CtxMenuItem {
                cmd: CtxCmd::CompressToZip,
                icon: "\u{E7B8}",
                label: "压缩为 ZIP",
                shortcut: "",
                enabled: true,
                danger: false,
                separator_before: !single_zip_selected,
            });
        }
        items.push(CtxMenuItem {
            cmd: CtxCmd::Terminal,
            icon: "\u{E756}",
            label: "在此打开终端",
            shortcut: "",
            enabled: true,
            danger: false,
            separator_before: true,
        });
    } else {
        items.push(CtxMenuItem {
            cmd: CtxCmd::NewFolder,
            icon: "\u{E8F4}",
            label: "新建文件夹",
            shortcut: "Ctrl+Shift+N",
            enabled: true,
            danger: false,
            separator_before: false,
        });
        items.push(CtxMenuItem {
            cmd: CtxCmd::Paste,
            icon: "\u{E77F}",
            label: "粘贴",
            shortcut: "Ctrl+V",
            enabled: has_clip,
            danger: false,
            separator_before: false,
        });
        items.push(CtxMenuItem {
            cmd: CtxCmd::Terminal,
            icon: "\u{E756}",
            label: "在此打开终端",
            shortcut: "",
            enabled: true,
            danger: false,
            separator_before: true,
        });
    }
    items.push(CtxMenuItem {
        cmd: CtxCmd::NativeExplorer,
        icon: "\u{E8B7}",
        label: "在原生资源管理器中显示",
        shortcut: "",
        enabled: true,
        danger: false,
        separator_before: false,
    });
    items.push(CtxMenuItem {
        cmd: CtxCmd::Properties,
        icon: "\u{E946}",
        label: "属性",
        shortcut: "",
        enabled: true,
        danger: false,
        separator_before: false,
    });
    items
}

/// Build the floating Liquid Glass context menu items for `Location::RecycleBin`.
pub fn build_recycle_bin_menu_items(has_sel: bool, has_any: bool) -> Vec<CtxMenuItem> {
    vec![
        CtxMenuItem {
            cmd: CtxCmd::Restore,
            icon: "\u{E777}",
            label: "还原",
            shortcut: "",
            enabled: has_sel,
            danger: false,
            separator_before: false,
        },
        CtxMenuItem {
            cmd: CtxCmd::RestoreAll,
            icon: "\u{E72C}",
            label: "全部还原",
            shortcut: "",
            enabled: has_any,
            danger: false,
            separator_before: false,
        },
        CtxMenuItem {
            cmd: CtxCmd::PermanentDelete,
            icon: "\u{E74D}",
            label: "永久删除",
            shortcut: "Del",
            enabled: has_sel,
            danger: true,
            separator_before: true,
        },
        CtxMenuItem {
            cmd: CtxCmd::EmptyRecycleBin,
            icon: "\u{E74D}",
            label: "清空回收站",
            shortcut: "",
            enabled: has_any,
            danger: true,
            separator_before: false,
        },
        CtxMenuItem {
            cmd: CtxCmd::NativeRecycleBin,
            icon: "\u{E8A7}",
            label: "打开原生回收站",
            shortcut: "",
            enabled: true,
            danger: false,
            separator_before: true,
        },
    ]
}

/// Compute clamped floating menu geometry and row hit rects within `[margin, win_size - margin]`.
pub fn compute_layout(
    anchor_x: f32,
    anchor_y: f32,
    win_w: f32,
    win_h: f32,
    dpi: f32,
    items: &[CtxMenuItem],
) -> ContextMenuLayout {
    let win_w = if win_w.is_finite() { win_w.max(0.0) } else { 0.0 };
    let win_h = if win_h.is_finite() { win_h.max(0.0) } else { 0.0 };
    let dpi = if dpi.is_finite() && dpi > 0.0 { dpi } else { 1.0 };
    let anchor_x = if anchor_x.is_finite() { anchor_x } else { 0.0 };
    let anchor_y = if anchor_y.is_finite() { anchor_y } else { 0.0 };

    if items.is_empty() || win_w <= 0.0 || win_h <= 0.0 {
        return ContextMenuLayout {
            scale: dpi.max(0.5),
            menu_rect: MenuRect {
                x: anchor_x.clamp(0.0, win_w).round(),
                y: anchor_y.clamp(0.0, win_h).round(),
                w: 0.0,
                h: 0.0,
            },
            separators: Vec::new(),
            item_rects: Vec::new(),
        };
    }

    // The window's minimum tracking size is in physical pixels. Fit the entire menu,
    // including separators, and use the same scale for drawing and hit testing.
    let sep_count = items.iter().filter(|i| i.separator_before).count();
    let height_dip = 2.0 * (8.0 + 6.0) + 30.0 * items.len() as f32 + 9.0 * sep_count as f32;
    let scale = dpi.max(0.5).min(win_w / 240.0).min(win_h / height_dip).max(0.5);
    let base_margin = (8.0 * scale).round();
    let margin_x = if win_w >= base_margin * 2.0 + 1.0 { base_margin } else { 0.0 };
    let margin_y = if win_h >= base_margin * 2.0 + 1.0 { base_margin } else { 0.0 };

    let avail_w = (win_w - margin_x * 2.0).max(0.0);
    let avail_h = (win_h - margin_y * 2.0).max(0.0);
    let menu_w = (224.0 * scale).round().min(avail_w).max(0.0);

    let pad_x = (6.0 * scale).round().min(((menu_w - 1.0) * 0.5).floor().max(0.0));
    let pad_y = (6.0 * scale).round().min(((avail_h - items.len() as f32) * 0.5).floor().max(0.0));
    let sep_h = if sep_count > 0 {
        let max_sep = ((avail_h - pad_y * 2.0 - items.len() as f32).max(0.0) / sep_count as f32).floor();
        (9.0 * scale).round().min(max_sep).max(0.0)
    } else {
        0.0
    };
    let rows_space = (avail_h - 2.0 * pad_y - sep_count as f32 * sep_h).max(0.0);
    let raw_row_h = rows_space / items.len() as f32;
    let row_h = if raw_row_h >= 1.0 {
        (30.0 * scale).round().min(raw_row_h.floor()).max(1.0)
    } else {
        raw_row_h.max(0.0)
    };
    let menu_h = (pad_y * 2.0 + items.len() as f32 * row_h + sep_count as f32 * sep_h).min(avail_h);

    let max_x = (win_w - menu_w - margin_x).max(margin_x);
    let max_y = (win_h - menu_h - margin_y).max(margin_y);
    let mx = anchor_x
        .clamp(margin_x, max_x)
        .round()
        .clamp(0.0, (win_w - menu_w).max(0.0));
    let my = anchor_y
        .clamp(margin_y, max_y)
        .round()
        .clamp(0.0, (win_h - menu_h).max(0.0));

    let item_w = (menu_w - pad_x * 2.0).max(0.0);
    let mut separators = Vec::with_capacity(sep_count);
    let mut item_rects = Vec::with_capacity(items.len());
    let mut cy = my + pad_y;
    for (idx, item) in items.iter().enumerate() {
        if item.separator_before {
            if sep_h > 0.0 {
                separators.push(cy + (sep_h * 0.5).round());
            }
            cy += sep_h;
        }
        item_rects.push((
            idx,
            MenuRect {
                x: mx + pad_x,
                y: cy,
                w: item_w,
                h: row_h,
            },
        ));
        cy += row_h;
    }

    ContextMenuLayout {
        scale,
        menu_rect: MenuRect {
            x: mx,
            y: my,
            w: menu_w,
            h: menu_h,
        },
        separators,
        item_rects,
    }
}

/// Resolve the target directory for "Open Terminal Here" from a context menu invocation.
/// Right-clicking a folder opens the terminal inside that folder; right-clicking a file or empty space
/// opens the terminal in the current directory.
pub fn resolve_ctx_terminal_dir(
    target_entry: Option<(&Path, bool)>,
    current_dir: Option<&Path>,
) -> Option<PathBuf> {
    if let Some((path, true)) = target_entry {
        return Some(path.to_path_buf());
    }
    current_dir.map(Path::to_path_buf)
}

/// Resolve `(select_item, fallback_dir)` for "Open in Native Explorer" from a context menu invocation.
/// Right-clicking an entry selects that entry; right-clicking empty space opens `current_dir` directly
/// (ignoring any unrelated stale selection).
pub fn resolve_ctx_native_explorer_target(
    target_entry: Option<&Path>,
    current_dir: Option<&Path>,
) -> (Option<PathBuf>, Option<PathBuf>) {
    match target_entry {
        Some(p) => (Some(p.to_path_buf()), current_dir.map(Path::to_path_buf)),
        None => (None, current_dir.map(Path::to_path_buf)),
    }
}

/// Resolve the target path for "Properties" from a context menu invocation.
/// Right-clicking an entry shows properties for that entry; right-clicking empty space shows properties
/// for `current_dir` (ignoring any unrelated stale selection).
pub fn resolve_ctx_properties_target(
    target_entry: Option<&Path>,
    current_dir: Option<&Path>,
) -> Option<PathBuf> {
    target_entry
        .map(Path::to_path_buf)
        .or_else(|| current_dir.map(Path::to_path_buf))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_layout_clamps_inside_window_bounds() {
        let items = build_explorer_menu_items(Some(true), true, true, false);
        assert!(items.iter().any(|i| i.cmd == CtxCmd::OpenNewTab));
        assert!(items.iter().any(|i| i.cmd == CtxCmd::Delete && i.danger));
        assert!(items.iter().any(|i| i.cmd == CtxCmd::CompressToZip));
        assert!(!items.iter().any(|i| i.cmd == CtxCmd::ExtractZip));

        // Right-click near bottom-right corner should clamp cleanly inside 800x600
        let layout = compute_layout(790.0, 590.0, 800.0, 600.0, 1.0, &items);
        assert!(layout.menu_rect.x >= 8.0);
        assert!(layout.menu_rect.y >= 8.0);
        assert!(layout.menu_rect.x + layout.menu_rect.w <= 800.0 - 8.0 + 0.5);
        assert!(layout.menu_rect.y + layout.menu_rect.h <= 600.0 - 8.0 + 0.5);

        // Negative / top-left anchor clamps to margin
        let tl = compute_layout(-20.0, -10.0, 800.0, 600.0, 1.0, &items);
        assert_eq!(tl.menu_rect.x, 8.0);
        assert_eq!(tl.menu_rect.y, 8.0);
    }

    #[test]
    fn zip_menu_last_action_fits_small_hidpi_clients() {
        let items = build_explorer_menu_items(Some(false), true, false, true);
        for (width, height, dpi) in [(920.0, 500.0, 1.5), (760.0, 480.0, 2.0), (760.0, 480.0, 3.0)] {
            let layout = compute_layout(width, height, width, height, dpi, &items);
            let menu = layout.menu_rect;
            assert!(menu.x + menu.w <= width && menu.y + menu.h <= height);
            let &(index, last) = layout.item_rects.last().unwrap();
            assert!(last.y + last.h < height);
            assert_eq!(layout.hit_test(&items, last.x + 2.0, last.y + last.h / 2.0), Some((index, CtxCmd::Properties)));
        }
    }

    #[test]
    fn menu_hit_testing_respects_enabled_and_outside_clicks() {
        let items = build_explorer_menu_items(Some(false), true, false, false);
        // Paste should be disabled when has_clip == false
        let paste_idx = items.iter().position(|i| i.cmd == CtxCmd::Paste).unwrap();
        assert!(!items[paste_idx].enabled);

        let layout = compute_layout(100.0, 100.0, 1080.0, 680.0, 1.0, &items);
        // Clicking first item ("打开") hits CtxCmd::Open
        let first_r = layout.item_rects[0].1;
        assert_eq!(
            layout.hit_test(&items, first_r.x + 10.0, first_r.y + 10.0),
            Some((0, CtxCmd::Open))
        );

        // Clicking disabled Paste item returns None
        let paste_r = layout.item_rects[paste_idx].1;
        assert_eq!(
            layout.hit_test(&items, paste_r.x + 10.0, paste_r.y + 10.0),
            None
        );

        // Clicking outside menu returns None and contains() is false
        assert!(!layout.contains(10.0, 10.0));
        assert_eq!(layout.hit_test(&items, 10.0, 10.0), None);
    }

    #[test]
    fn background_menu_includes_new_folder_and_shell_actions() {
        let items = build_explorer_menu_items(None, false, true, false);
        let cmds: Vec<CtxCmd> = items.iter().map(|i| i.cmd).collect();
        assert_eq!(
            cmds,
            vec![
                CtxCmd::NewFolder,
                CtxCmd::Paste,
                CtxCmd::Terminal,
                CtxCmd::NativeExplorer,
                CtxCmd::Properties,
            ]
        );
        assert!(items.iter().all(|i| i.enabled));
    }

    #[test]
    fn context_target_resolution_distinguishes_empty_space_folder_and_file() {
        let cur = Path::new(r"C:\Workspace");
        let sub = Path::new(r"C:\Workspace\SubDir");
        let file = Path::new(r"C:\Workspace\notes.txt");

        // Empty space right-click targets current directory for all three actions
        assert_eq!(resolve_ctx_terminal_dir(None, Some(cur)), Some(cur.to_path_buf()));
        assert_eq!(
            resolve_ctx_native_explorer_target(None, Some(cur)),
            (None, Some(cur.to_path_buf()))
        );
        assert_eq!(resolve_ctx_properties_target(None, Some(cur)), Some(cur.to_path_buf()));

        // Right-clicking a folder opens terminal inside that folder and targets it for explorer/properties
        assert_eq!(
            resolve_ctx_terminal_dir(Some((sub, true)), Some(cur)),
            Some(sub.to_path_buf())
        );
        assert_eq!(
            resolve_ctx_native_explorer_target(Some(sub), Some(cur)),
            (Some(sub.to_path_buf()), Some(cur.to_path_buf()))
        );
        assert_eq!(
            resolve_ctx_properties_target(Some(sub), Some(cur)),
            Some(sub.to_path_buf())
        );

        // Right-clicking a file opens terminal in current dir, while explorer/properties target the file
        assert_eq!(
            resolve_ctx_terminal_dir(Some((file, false)), Some(cur)),
            Some(cur.to_path_buf())
        );
        assert_eq!(
            resolve_ctx_native_explorer_target(Some(file), Some(cur)),
            (Some(file.to_path_buf()), Some(cur.to_path_buf()))
        );
        assert_eq!(
            resolve_ctx_properties_target(Some(file), Some(cur)),
            Some(file.to_path_buf())
        );
    }

    #[test]
    fn recycle_bin_menu_items_reflect_selection_and_danger_flags() {
        let empty = build_recycle_bin_menu_items(false, false);
        let cmds: Vec<CtxCmd> = empty.iter().map(|i| i.cmd).collect();
        assert_eq!(
            cmds,
            vec![
                CtxCmd::Restore,
                CtxCmd::RestoreAll,
                CtxCmd::PermanentDelete,
                CtxCmd::EmptyRecycleBin,
                CtxCmd::NativeRecycleBin,
            ]
        );
        assert!(!empty[0].enabled);
        assert!(!empty[1].enabled);
        assert!(!empty[2].enabled);
        assert!(empty[2].danger);
        assert!(!empty[3].enabled);
        assert!(empty[3].danger);
        assert!(empty[4].enabled);

        let with_sel = build_recycle_bin_menu_items(true, true);
        assert!(with_sel.iter().all(|i| i.enabled));
    }

    #[test]
    fn zip_context_menu_items_appear_for_single_zip_and_selected_entries() {
        // Single .zip selected: both ExtractZip and CompressToZip appear
        let zip_items = build_explorer_menu_items(Some(false), true, false, true);
        let extract_pos = zip_items
            .iter()
            .position(|i| i.cmd == CtxCmd::ExtractZip)
            .expect("ExtractZip should appear for single .zip");
        let compress_pos = zip_items
            .iter()
            .position(|i| i.cmd == CtxCmd::CompressToZip)
            .expect("CompressToZip should appear when selection is non-empty");
        assert!(zip_items[extract_pos].enabled);
        assert_eq!(zip_items[extract_pos].label, "解压到文件夹");
        assert!(zip_items[extract_pos].separator_before);
        assert!(zip_items[compress_pos].enabled);
        assert_eq!(zip_items[compress_pos].label, "压缩为 ZIP");
        assert!(!zip_items[compress_pos].separator_before);

        // Non-zip file or multi-selection: only CompressToZip appears
        let regular_items = build_explorer_menu_items(Some(false), true, false, false);
        assert!(!regular_items.iter().any(|i| i.cmd == CtxCmd::ExtractZip));
        let comp = regular_items
            .iter()
            .find(|i| i.cmd == CtxCmd::CompressToZip)
            .expect("CompressToZip should appear for selected regular items");
        assert!(comp.enabled);
        assert!(comp.separator_before);

        // Empty background right-click: neither archive item appears
        let bg_items = build_explorer_menu_items(None, false, false, false);
        assert!(!bg_items.iter().any(|i| i.cmd == CtxCmd::ExtractZip));
        assert!(!bg_items.iter().any(|i| i.cmd == CtxCmd::CompressToZip));
    }

    #[test]
    fn menu_layout_handles_negative_multimonitor_tiny_windows_hidpi_empty_and_disabled() {
        let items = build_explorer_menu_items(Some(true), true, true, true);

        // Negative multi-monitor coordinates clamp cleanly inside viewport
        let neg = compute_layout(-1920.0, -1080.0, 1280.0, 720.0, 1.5, &items);
        assert!(neg.menu_rect.x >= 0.0 && neg.menu_rect.y >= 0.0);
        assert!(neg.menu_rect.x + neg.menu_rect.w <= 1280.0 + 0.5);
        assert!(neg.menu_rect.y + neg.menu_rect.h <= 720.0 + 0.5);

        // Extreme HiDPI (2.5 / 3.0) on both large and small viewports fits all items
        for (w, h, dpi) in [(2560.0, 1440.0, 2.5), (2560.0, 1440.0, 3.0), (480.0, 320.0, 2.5), (360.0, 240.0, 3.0)] {
            let layout = compute_layout(w * 0.9, h * 0.9, w, h, dpi, &items);
            let m = layout.menu_rect;
            assert!(m.x >= 0.0 && m.y >= 0.0, "negative origin for {w}x{h}@{dpi}");
            assert!(m.x + m.w <= w + 0.5, "width overflow for {w}x{h}@{dpi}: {m:?}");
            assert!(m.y + m.h <= h + 0.5, "height overflow for {w}x{h}@{dpi}: {m:?}");
            let &(idx, last) = layout.item_rects.last().unwrap();
            assert!(last.y + last.h <= h + 0.5);
            assert_eq!(
                layout.hit_test(&items, last.x + last.w * 0.5, last.y + last.h * 0.5),
                Some((idx, items[idx].cmd))
            );
        }

        // Tiny / narrow windows (w < menu_w or h < menu_h, including degenerate 0x0) never panic or overflow
        for (w, h) in [(120.0, 80.0), (40.0, 20.0), (8.0, 5.0), (0.0, 0.0)] {
            let layout = compute_layout(50.0, 50.0, w, h, 2.5, &items);
            let m = layout.menu_rect;
            assert!(m.x >= 0.0 && m.y >= 0.0);
            assert!(m.x + m.w <= w + 0.5, "tiny width overflow for {w}x{h}: {m:?}");
            assert!(m.y + m.h <= h + 0.5, "tiny height overflow for {w}x{h}: {m:?}");
        }

        // Empty item list produces zero-area layout and never hits
        let empty_layout = compute_layout(100.0, 100.0, 800.0, 600.0, 1.0, &[]);
        assert_eq!(empty_layout.menu_rect.w, 0.0);
        assert_eq!(empty_layout.menu_rect.h, 0.0);
        assert!(empty_layout.item_rects.is_empty());
        assert!(!empty_layout.contains(100.0, 100.0));
        assert_eq!(empty_layout.hit_test(&[], 100.0, 100.0), None);

        // All-disabled item list never returns a hit
        let mut disabled = build_recycle_bin_menu_items(false, false);
        for item in &mut disabled {
            item.enabled = false;
        }
        let dis_layout = compute_layout(100.0, 100.0, 800.0, 600.0, 1.0, &disabled);
        for &(_, r) in &dis_layout.item_rects {
            assert_eq!(
                dis_layout.hit_test(&disabled, r.x + r.w * 0.5, r.y + r.h * 0.5),
                None
            );
        }

        // NaN / infinite inputs never panic
        let nan_layout = compute_layout(f32::NAN, f32::NEG_INFINITY, f32::NAN, 600.0, f32::NAN, &items);
        assert!(nan_layout.menu_rect.x.is_finite() && nan_layout.menu_rect.y.is_finite());
    }
}
