# MacDock V51.3 · Top-Right Clear Liquid Glass, One-Click Notification Clear & Restored Bottom Dock Wings

## 简体中文

1. **右上角全面升级为 Apple macOS 26 Tahoe 清透液态玻璃（Clear Liquid Glass）**
   - 移除控制中心、通知中心与后台托盘弹窗原先 17 DIP 强模糊与 `panel_glass` 压暗灰底，改用边界钳位微模糊（`blur_clamped`）与光学清透液态玻璃（`clear_glass` + `clear_glass_edge`）。
   - 控制中心主页与通知中心升级为无外层灰框的独立悬浮液态玻璃卡片（卡片间隙真透明且保留 `alpha=1` 命中底板避免误穿关闭），配合自动明暗墨水自适应（亮白应用窗口自动切换深色字与清晰滑块描边，深色/照片壁纸自动保持亮白文字与通透玻璃折射）。
   - 后台托盘弹窗新增单色模板图标自适应反色（亮底自动将白色系统音量/电池图标反色为深色，暗底自动将纯黑图标反色为亮色），全部托盘图标在任意背景下清晰锐利。
2. **通知中心真·一键清理与单条/分组悬浮删除**
   - 将原先仅内存隐藏且重开复现的「收起全部」升级为持久化「清除全部」，同步持久化 `%APPDATA%\MacDock-Preview-V2\notifications_dismissed.json`、推进未读角标基准时间，并在后台尽最大努力调用 Windows `UserNotificationListener::ClearNotifications()`，同时通过 `Ev::BadgesChanged` 即时消除 Dock 红点未读角标。
   - 通知卡片与折叠分组卡片均支持悬停右上角 `×` 按钮（替换时间戳零遮挡）及左滑持久化清除；刷新按钮不再错误清空已清理状态；分页按钮增加不可用态置灰。
3. **恢复底部程序坞两侧液态玻璃音乐播放与快捷锁屏胶囊（并修复控制中心媒体读取）**
   - 恢复 v50.0 重构时移除的底部左右翼胶囊（`src/dock_wings.rs`），与主 Dock 共用同一套 Direct3D 11 清透液态玻璃着色器与高度基线：左侧为音乐播放控制（上一首 / 播放暂停 / 下一首，支持原生音乐会话自动展开封面与歌名，无原生会话时自动回退系统媒体键兼容网页播放器），右侧为快捷系统操作（显示桌面 / 截图 / 锁屏确认）。
   - 使用 Win32 `SetWindowRgn` 精确合并左翼、主程序坞与右翼三个独立命中矩形，胶囊间隙及上方透明区 100% 保持跨进程点击穿透，不影响底层窗口输入。
   - 修复控制中心 `fly_cc.rs` 在 STA UI 线程同步调用 WinRT 媒体接口的退化，迁回后台 MTA 工作线程，并在控制中心底部快捷栏新增「锁屏」按钮。

## English

1. **Apple macOS 26 Tahoe Clear Liquid Glass for Top-Right Flyouts**
   - Replaced heavy 17 DIP zero-padded blur and luminance-crushing `panel_glass` on Control Center, Notification Center, and Tray popups with edge-clamped micro-blur (`blur_clamped`) and adaptive optical Clear Liquid Glass (`clear_glass` + `clear_glass_edge`).
   - Upgraded Control Center (Main) and Notification Center to floating modular Clear Liquid Glass cards with transparent gaps (backed by invisible `alpha=1` hit zones so gaps never mis-dismiss), adaptive light/dark ink polarity, high-contrast light-mode sliders, and automatic monochrome template tray icon inversion (`adaptive_tray_icon`) so white Speaker/Battery and dark glyphs stay legible on every backdrop.
2. **Persistent One-Click Clear All & Per-Item Notification Dismiss**
   - Replaced the memory-only "Collapse All" button with a persistent **Clear All** (`notifications_dismissed.json` + `Seen::advance_all` + best-effort background `UserNotificationListener::ClearNotifications()` + instant `Ev::BadgesChanged` Dock badge sync).
   - Added hover `×` dismiss buttons on individual cards and collapsed stacks (cleanly replacing timestamps with zero overlap), persistent swipe-to-clear, fixed Refresh not to resurrect cleared items, and dimmed disabled pager arrows.
3. **Restored Bottom Dock Music & Quick-Action Glass Wings (+ Control Center Media Fix)**
   - Restored the flanking bottom Dock Clear Liquid Glass capsules (`src/dock_wings.rs`) via multi-plate Direct3D 11 Pass 1 rendering: Left Music capsule (Previous / Play-Pause / Next, smoothly expanding to show album art and track info for native music players, with hardware media-key fallback for web players) and Right Quick Actions capsule (Show Desktop / Screenshot / Lock Screen confirmation).
   - Combined exact `[left_wing, main_dock, right_wing]` hit rectangles via Win32 `SetWindowRgn` so gaps and all headroom above remain 100% click-through to underlying apps.
   - Moved Control Center media polling back to an MTA background worker (fixing the v50.0 STA UI-thread regression) and added a Lock Screen quick button to Control Center's bottom capsule.
