# MacDock (`winbar-a`) — Windows 11 Crystal Liquid Glass Taskbar & Flyouts

纯 Rust + **GPUI 0.3.0** + **Pass-0 D3D11 `glass.hlsl` 同 SwapChain 混合合成层** + Win32 原生打造的 Windows 11 底部液态透明玻璃任务栏套件，保留 Windows 11 原生工作流与右下角原位状态体验，无 WebView / Electron 依赖。

## 架构亮点（GPUI 0.3.0 混合合成引擎）

- **单 HWND · 单 SwapChain 帧级原子液态玻璃**：基于最小补丁版 [`donalaaaaaaa/gpui`](https://github.com/donalaaaaaaa/gpui)（`macdock-glass-0.3`），在 GPUI `D3D11Renderer` 清屏之后、绘制 GPUI 原语之前注入 Pass-0 回调（[src/glass_pass.rs](src/glass_pass.rs)），使 `glass.hlsl` 实时窗后光学折射、边缘色散与光标透镜和上层 GPUI DirectWrite ClearType 控件在同一个 DirectComposition SwapChain 上零撕裂、零 1 帧滞后合成。
- **按需销毁释放显存**：仅底部 Dock 与右下角状态胶囊 2 个窗口常驻；全部浮层（快捷控制、Win+X、通知农历、隐藏托盘、多窗预览、悬浮提示、右键菜单与偏好设置）关闭即销毁 GPUI 窗口与 SwapChain。
- **新增 4 栏实时「MacDock 偏好设置 / 玻璃调参」窗口**：支持液态玻璃光学参数（磨砂度/边缘折射/不透明度/阴影/透镜/明暗模式）与 Dock 几何参数实时生效（原子持久化至 `config.json v3`，向下兼容 `v2`），并内置固定项管理、实时进程资源诊断与一键恢复原生任务栏。

## 核心特性

- **双胶囊底部布局**：
  - **居中液态玻璃 Dock**：`52dp` 高、`20dp` 圆角、自动预留底部 `66dp` AppBar 工作区（Explorer 重启后自动自愈）、全屏自动让位、支持多应用平滑缩容防碰撞、拖拽排序、拖入 `.exe/.lnk` 固定、多窗口分组与悬停标题列表、1:1 Lanczos-3 锐利图标渲染与原生 DirectWrite ClearType 文本。
  - **右下角原位状态胶囊**：锁定屏幕右下角原位（`^` 隐藏托盘代理 | `中`/`英` 真实输入法状态与切换 | `Wi-Fi · 音量 · 绿色充电电池` | 两行右对齐 `HH:MM / YYYY/M/D`）。
- **真·实时窗后光学折射浮层**（`glass.hlsl` + 三遍 O(1) 可分离平滑预处理 + 严格单调防折叠边缘折射 + 亮暗自动切字）：
  - **开始右键 / `Win+X`**：双列紧凑液态玻璃系统与电源卡片（`2×4` 系统工具 + 锁定/睡眠/二次确认重启与关机 + 同步任务栏/退出并恢复）。左键开始按钮与单按 `Win` 键保持 100% Windows 11 原生开始菜单。
  - **快捷控制 / `Win+A`**：无标题精简玻璃控制面板（真实 Wi-Fi / 蓝牙 / 节能 / 深浅外观开关 + 原生 Wi-Fi 渐进式高速扫描与蓝牙外设实时电量百分比二级页 + 真实内置屏亮度与 Core Audio 音量滑块 + 新版胶囊电量状态）。
  - **通知中心 + 中国农历 + 专注会话 / `Win+N`**：双分离液态玻璃卡片，通过系统内置 `winsqlite3.dll` 零依赖读取真实 `wpndatabase.db` Toast 通知（含应用小图标、单条关闭、全部清除、勿扰开关），内置 1900–2100 精确中国农历与可展开 6×7 月历及专注倒计时（自动联动勿扰）。
  - **隐藏托盘展开 (`^`)**：按需临时代理 `Shell_TrayWnd`，过滤系统内置重复音量/电池/网络图标，支持真实左右键与双击交互。
- **全局桌面/资源管理器右键玻璃化预设**：[`nilesoft/`](nilesoft/) 目录内置配套的 Nilesoft Shell 通透暗玻璃配置（`shell.nss` / `theme.nss` / `modify.nss` / `archive.nss`，含 7-Zip 原生解压/压缩菜单与浅色系统高对比图标适配）。
- **资源占用参考**：稳态独占内存约 **28.6 MB**、GPU 显存约 **25 MB**、空载 CPU **< 0.1%**，详见 [docs/资源占用记录.md](docs/资源占用记录.md)。
- **安全兜底**：内置 panic hook、全局紧急恢复快捷键 `Ctrl + Alt + Shift + Q` 以及 `--restore` 参数，随时无损恢复原生 Windows 11 任务栏。

## 构建、打包与运行

```powershell
# 一键构建便携版 ZIP + 原生安装/卸载包（输出到 dist/ 目录）
.\scripts\build-release.ps1

# 运行全部单元测试
cargo test

# 仅编译主程序 Release
cargo build --release

# 无侵入冒烟自检
.\target\release\winbar-a.exe --smoke-test

# 启动（支持 --portable 便携模式 / --autostart-on / --autostart-off / --quit / --restore）
.\target\release\winbar-a.exe
.\target\release\winbar-a.exe --restore
```

### 交付物说明（`dist/`）

- **`MacDock-v0.1.0-portable.zip`（便携免安装版）**：解压后直接双击 `MacDock.exe`，同目录含 `portable.flag`，全部配置写入同目录 `data\`，不污染 `%APPDATA%`，附带一键 `恢复原生任务栏.cmd` 与 `nilesoft/` 预设。
- **`MacDock-Setup-v0.1.0.exe`（原生安装/卸载包）**：单文件零依赖 Windows 安装向导（无需管理员权限，默认安装到 `%LOCALAPPDATA%\Programs\MacDock`），支持桌面/开始菜单快捷方式、开机自启、覆盖升级，并注册标准 Windows「应用和功能」一键卸载。

## 许可证

详见 [LICENSE](LICENSE)。
