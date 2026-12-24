# MacDock V51.0 · Transparent Dock & Native Windows Shell Takeover (Windows 11 x64)

## 简体中文

1. **全透明无底板程序坞，彻底去掉图标方框**
   - 默认启用全透明程序坞（`DockTransparent: true`）：Direct3D 11 管线直接跳过 Pass 1 液态玻璃底板着色器，并关闭 `Windows.Graphics.Capture` 实时桌面抓屏与壁纸条带模糊缓存，显著降低自身 RAM / VRAM。
   - 浮动图标改为柔和暗色接地阴影，运行指示点自带深色对比光晕，分隔线采用双对比度细线，在任意明暗壁纸上均清晰锐利。
   - 默认关闭图标圆角方框底板（`IconTiles: false`）；内置 Apps 启动图标改为透明背景 3×3 彩色圆点；回退图标改为圆形字标并请求更高清原生图标。
   - 修复 UWP / 商店应用图标匹配：严格优先透明无底板 `altform-unplated` 资源，不再被带纯色方框的 `scale-*` 图标抢先。
2. **Rust 原生接管高内存 Windows 壳层功能（无需管理员，退出 100% 可逆）**
   - **快捷键接管 + 内存守护（`win_takeover.rs`）**：低延迟 `WH_KEYBOARD_LL` 线程接管单击 `Win`（应用抽屉）、`Win+S` / `Win+Q`（Spotlight）、`Win+A`（控制中心）、`Win+N`（通知中心）、`Win+V`（原生剪贴板历史），完整保留 `Win+E/D/L/方向键/Shift+S/Tab` 等系统组合键。
   - 定期回收已被接管的 XAML / WebView2 壳层宿主：`StartMenuExperienceHost.exe`、`SearchHost.exe` / `SearchApp.exe`、`Widgets.exe` / `WidgetService.exe`、`ShellExperienceHost.exe`（绝不结束 `explorer.exe`）；并对隐藏任务栏后的 `explorer.exe` 与 MacDock 自身调用 `K32EmptyWorkingSet` 整理工作集。
   - 可逆每用户 HKCU 策略抑制小组件与搜索栏 Bing 预热，备份至 `%APPDATA%\MacDock-Preview-V2\win_policy_backup.json`；退出、关闭开关、崩溃或 `--restore` 时精确还原。
   - **原生剪贴板历史（`clipboard.rs`）**：`AddClipboardFormatListener` 零轮询监听，闲置 0% CPU / < 100 KB；支持筛选、置顶、删除、清空与自动 `Ctrl+V`。
   - **音量 / 静音 HUD（`osd.rs`）**：硬件音量键弹出底部半透明胶囊，1.3 秒淡出后立即释放 DIB。
   - **活动与内存监视器（`fly_sysmon.rs`）**：按需弹窗展示 CPU、系统内存、MacDock 占用、已回收壳层内存与高内存进程，支持一键回收 / 整理。
3. **设置与本地化**
   - 设置面板新增「接管与内存 / Takeover」标签；Dock 右键菜单可切换全透明模式。
   - 完整简体中文 / English / Bahasa Indonesia 文案。

## English

1. **Fully transparent frameless Dock**
   - Transparent Dock is now the default (`DockTransparent: true`): the D3D11 pipeline skips Pass 1 liquid-glass plate shading and never starts `Windows.Graphics.Capture` wallpaper capture / blur caches, cutting RAM and VRAM.
   - Icons sit on a soft grounded drop shadow with a dark contrast halo on running-app dots and dual-contrast separators, so they stay sharp on light or dark wallpapers.
   - Icon tile plates are off by default (`IconTiles: false`). The built-in Apps glyph is a frameless 3×3 color-dot grid; fallback glyphs are circular letter marks with higher-res native icons.
   - UWP / Store logo matching now strictly prefers unplated `altform-unplated` assets over boxed `scale-*` tiles.
2. **Native Rust takeover of heavy Windows shell hosts (no admin, fully reversible)**
   - **Hotkey takeover + memory guardian (`win_takeover.rs`)**: a low-latency `WH_KEYBOARD_LL` thread maps Win tap → Apps drawer, `Win+S` / `Win+Q` → Spotlight, `Win+A` → Control Center, `Win+N` → Notification Center, `Win+V` → native clipboard history, while leaving `Win+E/D/L/arrows/Shift+S/Tab` to Windows.
   - Recycles redundant XAML / WebView2 hosts MacDock now replaces (`StartMenuExperienceHost`, `SearchHost` / `SearchApp`, `Widgets` / `WidgetService`, `ShellExperienceHost`) without touching `explorer.exe`, and trims the working set of hidden-taskbar `explorer.exe` plus MacDock itself via `K32EmptyWorkingSet`.
   - Optional per-user HKCU policy suppression for Widgets and Bing search warmup is backed up to `%APPDATA%\MacDock-Preview-V2\win_policy_backup.json` and restored on quit, toggle-off, crash, or `--restore`.
   - **Clipboard history (`clipboard.rs`)**: `AddClipboardFormatListener`, idle 0% CPU / < 100 KB; search, pin, delete, clear, auto-paste.
   - **Volume / mute HUD (`osd.rs`)**: hardware volume keys show a bottom capsule that frees its DIB after a 1.3 s fade.
   - **Activity & memory monitor (`fly_sysmon.rs`)**: on-demand CPU / RAM / MacDock / reclaimed-shell stats and one-click working-set trim.
3. **Settings & localization**
   - New Settings tab **Takeover**; Dock context menu toggles transparent mode.
   - Full Simplified Chinese / English / Bahasa Indonesia strings.
