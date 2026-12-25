# MacDock V51.1 · Liquid Glass Dock + Frameless Icons, Crisp Tray, Full Chinese UI & Click-Through Fix

## 简体中文

1. **恢复半透明液态玻璃程序坞 + 无方框透明应用图标**
   - 默认恢复原有半透明液态玻璃程序坞底板（`DockTransparent: false`），同时默认关闭应用图标圆角方框底板（`IconTiles: false`），使应用图标与回收站一样通透无底板填充。
   - 新增配置版本迁移（`ConfigVersion: 2`）：从旧版升级时自动迁移至「液态玻璃底板 + 无方框图标」，此后在设置中手动调整的选项会被持久保留。
2. **彻底修复程序坞上方区域无法点击/输入的问题**
   - 原 `MacDockGpuWnd` 使用单一 `WS_EX_NOREDIRECTIONBITMAP` 窗口并预留了悬停标签与放大空间，而 Win32 `WM_NCHITTEST` 返回 `HTTRANSPARENT` 仅对同线程窗口生效，导致跨进程（如编辑器底部输入框与按钮）点击被透明预留区吞掉。
   - 现将 Direct3D 11 + DirectComposition 视觉层拆分为独立 `WS_EX_LAYERED | WS_EX_TRANSPARENT` 点击穿透窗口，输入命中窗口严格贴合可见程序坞底板与当前放大图标区域，彻底消除对上方/两侧应用的鼠标遮挡；同时修复 `WH_KEYBOARD_LL` 在锁屏（`Win+L`）或 UAC 后可能残留 Win 键状态的问题。
3. **修复系统托盘（后台应用）图标模糊并提升程序坞清晰度**
   - `gfx::icon_pixmap_native` 通过 `GetIconInfo` 读取托盘 `HICON` 原生像素尺寸按 1:1 提取，避免 GDI `DrawIconEx` 强制将 24×24 / 16×16 图标拉伸到 32×32 产生锯齿。
   - 托盘面板按 `SM_CXSMICON`（16 DIP，在 150% DPI 下精确对应 24×24 物理像素）整数像素对齐绘制，大图使用区域均值缩图（`resize_area`），消除二次重采样模糊。
   - 程序坞图标统一向系统请求 256 px 高清源并在 D3D11 采样器启用 `MipLODBias = -0.5` 保持静止锐度。
4. **全量简体中文界面**
   - 补齐顶部菜单栏（文件/编辑/视图/窗口/帮助）、左上角系统菜单（关于本机/系统设置/强制退出/睡眠/重启/关机/锁屏/自动隐藏/登录启动等）、程序坞设置全标签页、剪贴板历史与活动监视器的简体中文翻译。

## English

1. **Restored translucent Liquid Glass Dock + frameless transparent icons**
   - Restores `DockTransparent: false` by default while keeping `IconTiles: false` (frameless transparent icons like the Recycle Bin), with a one-time `ConfigVersion: 2` migration for existing configs.
2. **Fixed cross-process click blocking above the Dock**
   - Moves the Direct3D 11 + DirectComposition visual surface to a dedicated `WS_EX_LAYERED | WS_EX_TRANSPARENT` click-through window and tightly sizes the invisible hit window strictly to the visible Dock plate, so transparent headroom never blocks clicks or text input in underlying apps. Guards `WH_KEYBOARD_LL` against stale Win modifier state after Lock Screen / UAC.
3. **Crisp native-resolution system tray icons & sharper Dock icons**
   - Extracts tray `HICON`s at native dimensions (`GetIconInfo`), renders them pixel-aligned at `SM_CXSMICON` (16 DIP) with area-averaging downscale instead of GDI stretch + double Bicubic resampling, and requests 256 px Dock icons with `MipLODBias = -0.5`.
4. **Complete Simplified Chinese localization**
   - Translates all remaining Menu Bar titles, Apple/System menu entries, Settings tabs/options, Clipboard timestamps/counts, and Activity Monitor strings into Simplified Chinese.
