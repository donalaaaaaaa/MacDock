[English](README.md) | **简体中文**

# MacDock · Windows 11 原生 GPU 液态玻璃程序坞

![Windows 11](https://img.shields.io/badge/Windows-11%20x64-0078D4?logo=windows11&logoColor=white)
![Rust](https://img.shields.io/badge/Rust-Native-CE422B?logo=rust&logoColor=white)
![Direct3D 11](https://img.shields.io/badge/Renderer-Direct3D%2011%20%2B%20DirectComposition-6E4FB8)
[![License: MIT](https://img.shields.io/badge/License-MIT-34C759)](LICENSE)

面向 Windows 11 的轻量级原生 Rust macOS 风格桌面程序坞，集成顶部菜单栏、控制中心、纯 GPU 神奇效果、Spotlight 搜索、应用抽屉与 `Alt+Tab` 切换器。

<p align="center"><img src="docs/cover.png" alt="MacDock · Windows 桌面，从未如此优雅" width="600"></p>

## 核心优化特性

- **全透明无底板程序坞 & 无方框原生图标（默认启用）**：
  - 默认启用全透明程序坞（`DockTransparent: true`）：Direct3D 11 渲染管线直接跳过 Pass 1 玻璃底板着色器，同时完全禁用 `Windows.Graphics.Capture` 实时桌面抓取与壁纸模糊缓存，大幅降低自身内存与显存占用；浮动图标配有柔和接地阴影，运行指示点自带深色对比光晕，在任意明暗壁纸上均清晰锐利。
  - 彻底去除图标方框（`IconTiles: false`）：默认关闭圆角方框底板；内置 `Apps` 启动图标与回退图标改为无底板透明绘制；修复 `shell.rs` 的 UWP/商店应用图标匹配逻辑，优先选用透明无底板 `altform-unplated` 资源。
- **Rust 原生接管 Windows 高内存壳层功能（`win_takeover.rs` / `clipboard.rs` / `osd.rs` / `fly_sysmon.rs`）**：
  - **快捷键接管与壳层内存守护（`win_takeover.rs`）**：通过低延迟 `WH_KEYBOARD_LL` 线程接管 `Win` 单击（→ 应用抽屉）、`Win+S`/`Win+Q`（→ Spotlight）、`Win+A`（→ 控制中心）、`Win+N`（→ 通知中心）、`Win+V`（→ Rust 剪贴板），同时保留 `Win+E/D/L/方向键/Shift+S/Tab` 等原生组合键；自动回收并抑制冗余的 Windows 11 XAML/WebView2 壳层宿主（`StartMenuExperienceHost.exe`、`SearchHost.exe`、`Widgets.exe`、`ShellExperienceHost.exe`），定期整理 `explorer.exe` 与自身工作集内存，并完整备份/恢复所有每用户 HKCU 策略（退出或 `--restore` 100% 还原）。
  - **原生 Rust 剪贴板历史（`clipboard.rs`）**：接管 `Win+V` 替代重型 `TextInputHost.exe`，基于 `AddClipboardFormatListener` 零轮询被动监听（闲置 0% CPU、< 100 KB 内存），支持实时搜索、置顶、删除与一键自动粘贴，面板关闭后 0 MB 界面内存。
  - **原生 Rust 音量悬浮 HUD（`osd.rs`）**：接管硬件音量/静音键提示替代 `ShellExperienceHost.exe`，隐藏后立即释放 DIB 显存/内存（闲置 0 字节）。
  - **轻量级活动与内存监视器（`fly_sysmon.rs`）**：按需弹窗实时展示 CPU、系统内存、MacDock 内存占用、已回收 Windows 壳层内存与高内存进程，支持一键回收/整理工作集（关闭即 0 MB）。

## V50.0 基础特性

- **100% GPU 液态玻璃管线（`dock_gpu.rs` + `dock.hlsl`）**：彻底移除每帧 CPU 软渲染与 `UpdateLayeredWindow` 回传，基于 Direct3D 11 + DirectComposition 零拷贝合成；HLSL 单次绘制解析 SDF 圆角、多层外阴影、边缘色散折射与实时鼠标液态透镜，图标自动生成硬件 Mipmap，CPU 帧耗时 `< 0.1 ms`，稳跑 120–360Hz，静止 0% 占用。
- **统一解析弹簧物理引擎（`anim.rs`）**：闭式阻尼谐振子解析解（60–360Hz 完全刷新率无关），支持任意中途折返速度继承，覆盖图标放大波、自动隐藏、按压弹性压缩回弹、拖拽速度感应摆动、抛物线落地挤压弹跳及灵动岛式形变悬停标签。
- **纯 GPU 神奇效果（`genie.rs` + `genie_gpu.rs`）**：Direct3D 11 + 4× MSAA 贝塞尔漏斗吸入与回弹，支持中途反向展开，无磁盘快照残留。
- **精简实用**：首次启动自适应发现固定应用（默认上限 10）、自动隐藏失效空位、多屏程序坞、下载栈、文件拖拽打开/丢入回收站、托盘微信唤回、实时 DWM 窗口预览、`Alt+Space` 搜索与 `Alt+Tab` / `Alt+\`` 切换。

## 使用与恢复任务栏

- 解压便携版 ZIP（保留 `fonts` 文件夹）双击 **`macdock.exe`** 即可运行；单应用图标尺寸与替换可使用 **`IconTool.exe`**。
- 点击左上角菜单 → **退出程序坞**（关闭菜单栏时右键程序坞空白处）可正常恢复任务栏。
- 异常恢复任务栏：`.\macdock.exe --restore`
- 本地配置位于 `%APPDATA%\MacDock-Preview-V2\config.json`（[中文快速说明](docs/quick-start.zh-CN.txt) · [版本更新说明](docs/release-v51.0.md)）。

## 从源码构建（Windows 11 x64）

```powershell
rustup toolchain install stable-x86_64-pc-windows-gnu
cargo +stable-x86_64-pc-windows-gnu test --locked --target x86_64-pc-windows-gnu
cargo +stable-x86_64-pc-windows-gnu build --release --locked --target x86_64-pc-windows-gnu
Copy-Item -LiteralPath .\fonts -Destination .\target\x86_64-pc-windows-gnu\release -Recurse -Force
.\target\x86_64-pc-windows-gnu\release\macdock.exe
```

## 来源与许可

基于 [GodrezJr2/MacDock](https://github.com/GodrezJr2/MacDock) 与 [Yuniuy/MacDock](https://github.com/Yuniuy/MacDock) 精简重构，沿用 [MIT 许可证](LICENSE)。字体（[Inter](fonts/Inter-OFL.txt)、[思源黑体](fonts/SourceHanSans-OFL.txt)）遵循 SIL OFL。
