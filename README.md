# MacDock (`winbar-a`) — Windows 11 Crystal Liquid Glass Taskbar & Flyouts

纯 Rust + Win32 + Direct3D 11 + DirectComposition + HLSL 原生重写的 Windows 11 底部液态透明玻璃任务栏套件，保留 Windows 11 原生工作流与右下角原位状态体验，无 WebView / Electron 依赖。

## 核心特性

- **双胶囊底部布局**：
  - **居中液态玻璃 Dock**：`52dp` 高、`20dp` 圆角、自动预留底部 `66dp` AppBar 工作区（Explorer 重启后自动自愈）、全屏自动让位、支持多应用平滑缩容防碰撞、拖拽排序、拖入 `.exe/.lnk` 固定、多窗口分组与悬停标题列表、1:1 Lanczos-3 锐利图标渲染与原生 DirectWrite ClearType 文本。
  - **右下角原位状态胶囊**：锁定屏幕右下角原位（`^` 隐藏托盘代理 | `中`/`英` 真实输入法状态与切换 | `Wi-Fi · 音量 · 绿色充电电池` | 两行右对齐 `HH:MM / YYYY/M/D`）。
- **真·实时窗后光学折射浮层**（`glass.hlsl` + 三遍 O(1) 可分离平滑预处理 + 严格单调防折叠边缘折射 + 亮暗自动切字）：
  - **开始右键 / `Win+X`**：双列紧凑液态玻璃系统与电源卡片（`2×4` 系统工具 + 锁定/睡眠/二次确认重启与关机 + 同步任务栏/退出并恢复）。左键开始按钮与单按 `Win` 键保持 100% Windows 11 原生开始菜单。
  - **快捷控制 / `Win+A`**：无标题精简玻璃控制面板（真实 Wi-Fi / 蓝牙 / 节能 / 深浅外观开关 + 真实内置屏亮度与 Core Audio 音量滑块 + 实时电池遥测）。
  - **通知中心 + 中国农历 + 专注会话 / `Win+N`**：双分离液态玻璃卡片，通过系统内置 `winsqlite3.dll` 零依赖读取真实 `wpndatabase.db` Toast 通知（含应用小图标、单条关闭、全部清除、勿扰开关），内置 1900–2100 精确中国农历与可展开 6×7 月历及专注倒计时（自动联动勿扰）。
  - **隐藏托盘展开 (`^`)**：按需临时代理 `Shell_TrayWnd`，过滤系统内置重复音量/电池/网络图标，支持真实左右键与双击交互。
- **全局桌面/资源管理器右键玻璃化预设**：[`nilesoft/`](nilesoft/) 目录内置配套的 Nilesoft Shell 通透暗玻璃配置（`shell.nss` / `theme.nss` / `modify.nss`）。
- **安全兜底**：内置 panic hook、全局紧急恢复快捷键 `Ctrl + Alt + Shift + Q` 以及 `--restore` 参数，随时无损恢复原生 Windows 11 任务栏。

## 构建与运行

```powershell
# 运行全部单元测试
cargo test

# 编译 Release 可执行文件
cargo build --release

# 无侵入冒烟自检
.\target\release\winbar-a.exe --smoke-test

# 启动（或一键恢复原生任务栏）
.\target\release\winbar-a.exe
.\target\release\winbar-a.exe --restore
```

## 许可证

详见 [LICENSE](LICENSE)。
