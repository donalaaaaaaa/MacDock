# MacDock V51.4 · Airy Adaptive Dock Wings, Pure-Rust Liquid Glass Alerts & Zero-RAM Native Screenshot

## 简体中文

1. **底部程序坞两侧翼胶囊自适应加宽留白与零晃动锚定（`dock_wings.rs`）**
   - 将左右翼胶囊由紧贴主 Dock 的固定 `12 DIP` 间距升级为锚定主 Dock 静息边缘的自适应间距（主流屏幕静息约 `44–56 DIP`，本机 2560×1600 150% 缩放下约 `52 DIP`），悬停放大主 Dock 时主底板柔和膨胀进入留白区，左右两翼全程零像素晃动且中间间隙 100% 保持点击穿透。
   - 同步将底部主 Dock `fit_window` 水平余量扩容至 `+820 DIP`，并使翼胶囊内 3 枚按钮与半圆端帽严格同心对齐、展开态音乐封面三向等距。
2. **全仓替换 Windows 原生 `MessageBoxW` 为纯 Rust 液态玻璃确认框（`alert.rs`）**
   - 彻底移除全仓全部 8 处 Win32 `MessageBoxW` 弹窗（锁屏、退出程序坞、关闭窗口/退出应用、重启/关机、睡眠失败提示与菜单退出防护），统一改为自适应浅/深清透液态玻璃弹窗：关闭即销毁窗口并归还工作集内存（闲置 0 字节显存），支持 `Esc` 取消、`Tab`/方向键切换焦点（默认安全焦点落于取消键且仅键盘导航时显示焦点环）。
   - 回收站清空与拖删同步去壳层化：「清空回收站」走液态玻璃危险确认后在后台静默调用 `SHEmptyRecycleBinW(SHERB_NOCONFIRMATION | SHERB_NOPROGRESSUI | SHERB_NOSOUND)`；拖放文件到回收站设置静默标志避免弹出旧版 Explorer 框。
3. **纯 Rust 原生 144Hz 区域截屏（`snip.rs`）与 `Win+Shift+S` / `ScreenClippingHost.exe` 接管**
   - 右翼截图按钮与 `Win+Shift+S` 不再唤起高内存 WinUI3 `ms-screenclip:` / `ScreenClippingHost.exe` + `SnippingTool.exe`，改由纯 Rust 虚拟屏 1:1 采集 + 局部脏矩形 `BitBlt` 遮罩完成框选（支持 `Enter` 截取当前显示器、`Esc`/右键取消），松手后同步写入 24bpp `CF_DIB` 剪贴板并后台通过 WIC 无损保存 PNG 至 `Pictures\Screenshots`，弹出对称液态玻璃完成提示（`osd::show_toast`）并立即释放全部缓冲与工作集内存。
   - 将 `ScreenClippingHost.exe` 安全纳入 `win_takeover.rs` 壳层内存守护回收清单。

## English

1. **Airy Adaptive Dock Wing Spacing & Zero-Jitter Static Anchors (`dock_wings.rs`)**
   - Replaced the tight fixed `12 DIP` gap with an adaptive resting-edge anchor (`~44–56 DIP` at rest, `~21–34 DIP` at peak magnification), so the left Music capsule and right Quick-Action capsule stay rock-steady (`0 px` shift) during main Dock magnification while preserving 100% click-through gaps.
   - Expanded primary bottom Dock `fit_window` headroom to `+820 DIP` and aligned outer wing buttons concentrically with the semicircle pill caps.
2. **Pure-Rust Apple Clear Liquid Glass Alert Modal (`alert.rs`) — Zero `MessageBoxW` Calls Remaining**
   - Replaced all 8 Win32 `MessageBoxW` dialogs across `dock.rs`, `dock_wings.rs`, `menubar.rs`, and `switcher.rs` with a non-blocking, thread-safe Clear Liquid Glass alert sheet with adaptive light/dark polarity, keyboard navigation (`Esc`/`Tab`/`Enter`), and instant surface & working-set release on close (0 bytes idle).
   - Upgraded Recycle Bin empty (`SHEmptyRecycleBinW` with silent flags behind our Liquid Glass confirmation modal) and drag-to-Trash (`FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI`) to eliminate legacy Explorer dialogs.
3. **Pure-Rust Zero-Idle-RAM Region Screenshot (`snip.rs`) + `Win+Shift+S` / `ScreenClippingHost.exe` Takeover**
   - Replaced heavy WinUI3 `ms-screenclip:` with a native virtual-screen 1:1 dirty-rect `BitBlt` capture overlay (`Enter` captures active monitor, `Esc`/right-click cancels), synchronous 24bpp `CF_DIB` clipboard copy, background WIC PNG save to `Pictures\Screenshots`, symmetric Clear Liquid Glass toast (`osd::show_toast`), and immediate working-set release.
   - Added `Win+Shift+S` interception and safe `ScreenClippingHost.exe` reclamation to `win_takeover.rs`.
