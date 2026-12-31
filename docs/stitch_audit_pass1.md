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

## 待二轮跟进的后端增强 Backlog（已记录于 Stitch Insights）

- `src/shell.rs`：进一步收紧 `.lnk`/URI 参数与 `ShellExecuteW` 启动白名单校验、对齐多进程匹配边界与图标提取缓冲检查（`2d054980`、`01c1aff5`、`eb2e6306`）。
- `src/wallpaper.rs` & `src/taskbar.rs`：大壁纸 WIC 尺寸上限与 COM RAII 守卫、UWP/跨屏全屏检测增强与任务栏恢复备份校验（`8224d263`、`4035e50e`、`690590ba`、`40720812`、`b80aa4fa`）。
- `nilesoft/archive.nss`：7-Zip 菜单路径引号转义与可执行路径限定（`df57a32c`）。
- `installer/src/main.rs`：补齐安装器单元测试与 `setup_wndproc` 指针借用重构（`bf600268`）。
- **Stitch 二轮审计**：待 `feat/gpui` 合并至主分支后，新增针对 GPUI UI 层（`src/ui/*`、`src/core/*`、`src/glass_pass.rs`）的全量二轮审计 Loop。
