# Stitch Loop Pass-1 后端安全与质量审计记录

> 审计时间：2026-12-31
> Stitch Workspace：`MacDock`（`workspaces/8be58202-3580-43e3-af32-fe40a126b61e`）
> 审计基线：`donalaaaaaaa/MacDock` @ `codex/v49.2`（`baf77b7` / tag `v0.1.0-d3d11-baseline`）
> 模式：4 条正交只读 Insights Loop（不自动开 PR），聚焦 GPUI 迁移后仍复用的底层 Win32 / HLSL / 安装器模块。

## 4 条审计轨道总览（共 40 条已验证洞察）

| 轨道 | Goal ID | 审计主题 | 洞察数 |
|---|---|---|---:|
| Track 1 | `fnxa1ZUY3Qc` | 并发死锁、锁顺序、COM 单元与 Win32 线程安全 | 10 |
| Track 2 | `tHaPjVhpEu0` | `unsafe` FFI UB、Win32/D3D11/COM 句柄泄漏与安全漏洞 | 12 |
| Track 3 | `Ea8BN4RcZUk` | 运行时 Bug、Panic 路径、多屏/DPI 边界与任务栏自愈 | 12 |
| Track 4 | `XoDFvd01Tj0` | 死代码、冗余 Cargo/Win32 特性、重复工具函数与测试缺口 | 6 |

## 已在 `feat/gpui` 分支直接根治的高危项

1. **[P0] `src/tray.rs`：`WM_COPYDATA` 空指针解引用、消息伪造与多屏负坐标截断**（`9c53bcd6`）
   - 补齐 `lp.0 == 0` 空指针保护、`cbData <= 65536` 上限校验、`std::panic::catch_unwind` FFI 屏障；
   - 校验目标窗口句柄 `IsWindow` 并拒绝 `HWND_BROADCAST`（`0xFFFF`）与 `< WM_USER` 系统消息回调；
   - 修正 `send_mouse` / `on_identify` 中 `i32 -> u16` 符号位打包，防止负坐标多屏错位。
2. **[P0] `src/sysctl.rs`：渐进式 Wi-Fi 扫描回调 UAF、句柄泄漏与切片 Provenance UB**（`e563a779` / `433417cc`）
   - 引入 `WlanScanGuard` RAII 守卫 + `Arc<(Mutex<bool>, Condvar)>`，确保异常/panic 展开时必注销 `WlanRegisterNotification` 并释放 `WlanCloseHandle`，注销失败时拒绝提前释放回调上下文；
   - 用 `std::ptr::addr_of!((*net_ptr).Network)` 替代 `[T; 1]::as_ptr()` 修复切片 provenance UB。
3. **[P0 / P1] `installer/src/main.rs`：卸载目录无校验递归删除与自删除命令注入/劫持**（`7866f791` / `8ca06868`）
   - 新增 `is_safe_uninstall_dir`（校验规范化深度、MacDock 标记文件，并拒绝 Desktop / LocalAppData / UserProfile / SystemRoot / ProgramFiles 等系统或用户根目录）；
   - 仅删除已知安装产物文件，改用非递归 `fs::remove_dir` / `rmdir /Q`；
   - 自删除命令改用绝对路径 `%SystemRoot%\System32\cmd.exe` 与 `ping.exe`，并拦截所有 cmd 元字符。
4. **[P1] `src/sysctl.rs` & `src/notify_cal.rs`：无限定 `LoadLibraryW` DLL 劫持与句柄泄漏**（`4ec518c8`）
   - `powrprof.dll` 与 `winsqlite3.dll` 统一改为 `LoadLibraryExW(..., LOAD_LIBRARY_SEARCH_SYSTEM32)` 并用 `OnceLock` 缓存（`winsqlite3.dll` 符号解析失败时补齐 `FreeLibrary`）。
5. **[P1] `src/sysctl.rs`：后台无线电切换线程缺失 WinRT COM 初始化**（`5fe0d1a5`）
   - 在 `set_radio_on` 内补齐 `CoInitializeEx(COINIT_MULTITHREADED)` 与配对 `CoUninitialize`。
6. **[P1] `src/hotkeys.rs`：低级键盘钩子逐出风险、修饰键卡死与启停竞态**（`596d1cd1` / `97ada70a`）
   - 将 `SendInput` 掩码按键移出 `WH_KEYBOARD_LL` 回调至独立异步通道线程，避免触发 300ms 静默逐出；
   - `set_enabled` 切换及 `stop()` 时重置 `KeyState` 并清空 `TARGET_HWND`；
   - 启动时通过 `PeekMessageW` + `sync_channel` 确保消息队列与钩子就绪后再发布线程 ID，`GetMessageW` 改判 `.0 > 0`。
7. **[P1] 旧自研 D3D11 后端与缓冲区/重置隐患**（`3b75db6f` / `f7ca7874`）
   - 随 GPUI 迁移整体移除旧 `src/gpu.rs`、`src/text.rs` 及 Pass-2 渲染代码，改由 GPUI `D3D11Renderer` + 按设备指针自动重建的 [src/glass_pass.rs](file:///d:/.gemini/MacDock/src/glass_pass.rs) 承载。
8. **[P2] `src/glass.hlsl`：负底数 `pow()` 未定义行为 / NaN 隐患**（`2d512d24`）
   - 为 `ps_plate` 中全部 `pow()` 补齐 `max(..., 0.0)` / `abs(...)` 保护并避免中心线 `sign(0)` 零梯度。
9. **[P2] `src/config.rs`：非原子写入截断风险**（`9a3cd413`）
   - 升级至 `config.json v3`（向下兼容 `v2`），采用同目录 `.json.tmp` + `rename` 原子落盘并校验所有浮点范围。

## 全部清零的二轮后端与安装器加固项（均已落地于 `feat/gpui` 并补齐单元测试）

10. **[P1] `src/shell.rs`：远程 UNC 凭据泄露拦截、PIDL 帧校验、`.lnk` 递归深度限制与启动白名单**（`01c1aff5` / `2d054980` / `8224d263` / `eb2e6306` / `5b2e1ea1`）
    - 新增 `is_unc_path` 在 `.lnk` 解析、图标解码、WIC 图片加载与 `ShellExecuteW` 启动链路全线拦截 `\\server\...` / `//...` / `\\?\UNC\...`（放行本地 `\\?\C:\...`）；
    - 新增 `validate_pidl_bytes` 在调用 `SHCreateItemFromIDList` 前验证 `SHITEMID` 长度链完整性，避免越界堆读；
    - 为 `extract_icon_hi_res` 加入 `MAX_LNK_ICON_DEPTH = 3` 与自引用检测，阻止循环 `.lnk` 栈溢出；
    - 重写 `hbitmap_pixels` 与 `hicon_to_pixmap`：校验空 DIB 指针、行步长与整数溢出，补齐非 DIB 位图的 `GetDIBits` 回退与零 Alpha 不透明图标修补；
    - 修复 `AppIdentity::matches_window` 未锚定子串误匹配，改为词元边界精确匹配 `aumid_matches_exe_stem`，为 `ShellTracker` PID 缓存加入 15s TTL；
    - 新增 `resolve_safe_launch` 与 `system32_tool_path`：系统工具（`explorer.exe` / `shutdown.exe` / `taskmgr.exe` / `*.msc`）统一解析至 `%SystemRoot%\System32`，`wt.exe` 优先定位至 `%LOCALAPPDATA%\Microsoft\WindowsApps\wt.exe`，`shell:` 目标拦截元字符并加引号传递。
11. **[P1 / P2] `src/wallpaper.rs`：COM RAII 守卫、大尺寸 OOM 上限与纯黑桌面兼容**（`8224d263` / `4035e50e` / `01c1aff5` / `f5a2496b`）
    - 引入 `ComGuard` 仅在 `CoInitializeEx` 成功时 `CoUninitialize`；拒绝 UNC 壁纸路径并将 `SPI_GETDESKWALLPAPER` 缓冲扩至 1024 `u16`；
    - 限制最大尺寸 `16384px` 与 `64M` 像素并使用 `checked_mul`，全面空检 `GetDC` / `CreateCompatibleDC` / `CreateDIBSection` 指针与 `SelectObject`；
    - `capture_via_progman` 仅在配置非纯黑壁纸/背景色时才拒绝全黑截屏，避免纯黑桌面被旧缓存覆盖；`solid_background` 兜底降级 `1x1` 不再 panic。
12. **[P1 / P2] `src/taskbar.rs` & `src/core/win_bridge.rs`：AppBar 泄漏修复、UWP/跨屏全屏检测与备份保护**（`690590ba` / `40720812` / `b80aa4fa` / `2c9dd01e` / `2d632319` / `5ab2cff4`）
    - `reset_appbar_registration` / `ensure_bottom_reserved` / `reserve_bottom` 在重注册或更换句柄前必先 `ABM_REMOVE`，消除 AppBar 泄漏；
    - 在 [src/core/win_bridge.rs](file:///d:/.gemini/MacDock/src/core/win_bridge.rs) 与 [src/ui/mod.rs](file:///d:/.gemini/MacDock/src/ui/mod.rs) 响应 `CB_APPBAR`（`ABN_POSCHANGED` / `ABN_FULLSCREENAPP`）；
    - `is_foreground_fullscreen` 新增 `DWMWA_CLOAKED` 过滤、`DWMWA_EXTENDED_FRAME_BOUNDS` 边界判定，支持跨屏全屏与非最大化 UWP `ApplicationFrameWindow`；
    - `restore()` 优先读取磁盘 `taskbar_state.txt` 避免覆盖崩溃前原始状态，先确认 `explorer_taskbar()` 并异步 `ShowWindowAsync` 恢复后再删除备份。
13. **[P1 / P2] `src/tray.rs` & `src/ime.rs`：托盘广播自过滤、安全析构顺序与 UWP/提权窗口 IME 回退**（`d2b314e8` / `c7d27589` / `f9db0975` / `5ab2cff4`）
    - `broadcast_taskbar_created` 跳过自身 PID，避免自触发重新隐藏任务栏；`stop()` 使用 `try_borrow_mut()` 防重入 panic；`restore_on_panic` 等待代理窗口销毁后再广播，并为 `--restore` 新增 `notify_taskbar_restored()`；
    - `src/ime.rs` 全面采用 `SMTO_ABORTIFHUNG | SMTO_BLOCK` 防止重入调度；通过 `GetGUIThreadInfo` + `ApplicationFrameWindow` 子窗定位 UWP 编辑线程；UIPI 阻断时保留上次已知状态并在切换失败时回退至 `Win+Space`。
14. **[P2] `src/notify_cal.rs` & `src/sysctl.rs`：专注勿扰退出恢复、SQLite 无锁读取、WMI 有界超时与防覆盖刷新**（`829244cf` / `1ba91bac` / `20b258f7` / `0a126b69` / `2c9dd01e` / `add126e5`）
    - `FocusTimer` 新增 `Drop` 与全局 `FOCUS_DND_BACKUP` / `restore_focus_dnd_on_exit()`，挂接正常退出、panic 钩子与 `--restore`，修复到期后 `toggle_pause` 状态错乱；
    - `load_notifications` 改为三阶段（先完整读取并关闭 SQLite -> 短锁过滤 -> 无锁 XML/Shell 解析），`DismissStore` 改为锁外原子落盘且不再误清 7 天前已忽略通知；`parse_toast_text_nodes` 兼容自闭合 `<text .../>` 与十进制/十六进制数字实体；
    - `src/sysctl.rs` 将 `WBEM_INFINITE` 改为 3000ms 有界超时，新增 `REFRESH_IN_FLIGHT` 单飞守卫与各开关代际计数，修复 `extract_bt_mac_hex` 多字节 UTF-8 切片 panic、`DeviceIoControl` `lpBytesReturned` 参数、多网卡偏好、双模蓝牙合并与暗色模式异步广播，移除生产构建 `#[allow(dead_code)]`。
15. **[P1 / P2] `nilesoft/archive.nss`、`installer/` 与 `Cargo.toml`：右键菜单转义、安装器无别名 UB 与工作区可测试性**（`df57a32c` / `bf600268` / `62f0af6e` / `7c12e6be` / `624046e6` / `57b998e7`）
    - `nilesoft/archive.nss` 拒绝 UNC 路径、优先信任 `HKLM` / `Program Files\7-Zip`，修复盘符根目录 `-o"D:\\"` 引号转义并清理归档名中的 `..` 路径穿越片段；
    - `installer/src/main.rs` 消除 `setup_wndproc` 跨模态重入借用 UB 并将 `UiState` 释放移至 `WM_NCDESTROY`，移除全部 11 处控件创建 `.unwrap()`，修复 `GetMessageW <= 0` 退出条件、`REG_SZ` 类型校验、`ComStaGuard`、`arg_value` 邻接标志校验，并补齐 3 组安全单元测试；
    - `installer/build.rs` 支持 debug/test 占位构建以解除 `cargo test --workspace` 阻塞（Release 仍严格校验真实载荷）；
    - 清理 `Cargo.toml` / `installer/Cargo.toml` 冗余 `windows-core` 及 8 项未使用 Win32/WinRT 特性。

## 下一步：Stitch 二轮审计

- 本轮全部 40 条 Pass-1 后端洞察已清零（代码修复 + 回归测试通过）。
- 待 `feat/gpui` 合并至主分支后，可再开启针对新 GPUI UI 层（`src/ui/*`、`src/core/*`、`src/glass_pass.rs`）的 Stitch Pass-2 审计 Loop。
