[English](README.md) | **简体中文**

# MacDock · Windows 11 原生 GPU 液态玻璃程序坞

![Windows 11](https://img.shields.io/badge/Windows-11%20x64-0078D4?logo=windows11&logoColor=white)
![Rust](https://img.shields.io/badge/Rust-Native-CE422B?logo=rust&logoColor=white)
![Direct3D 11](https://img.shields.io/badge/Renderer-Direct3D%2011%20%2B%20DirectComposition-6E4FB8)
[![License: MIT](https://img.shields.io/badge/License-MIT-34C759)](LICENSE)

面向 Windows 11 的轻量级原生 Rust macOS 风格桌面程序坞，集成顶部菜单栏、控制中心、纯 GPU 神奇效果、Spotlight 搜索、应用抽屉与 `Alt+Tab` 切换器。

<p align="center"><img src="docs/cover.png" alt="MacDock · Windows 桌面，从未如此优雅" width="600"></p>

## V50.0 核心特性

- **100% GPU 液态玻璃管线（`dock_gpu.rs` + `dock.hlsl`）**：彻底移除每帧 CPU 软渲染与 `UpdateLayeredWindow` 回传，基于 Direct3D 11 + DirectComposition 零拷贝合成；HLSL 单次绘制解析 SDF 圆角、多层外阴影、边缘色散折射与实时鼠标液态透镜，图标自动生成硬件 Mipmap，CPU 帧耗时 `< 0.1 ms`，稳跑 120–360Hz，静止 0% 占用。
- **统一解析弹簧物理引擎（`anim.rs`）**：闭式阻尼谐振子解析解（60–360Hz 完全刷新率无关），支持任意中途折返速度继承，覆盖图标放大波、自动隐藏、按压弹性压缩回弹、拖拽速度感应摆动、抛物线落地挤压弹跳及灵动岛式形变悬停标签。
- **纯 GPU 神奇效果（`genie.rs` + `genie_gpu.rs`）**：Direct3D 11 + 4× MSAA 贝塞尔漏斗吸入与回弹，支持中途反向展开，无磁盘快照残留。
- **精简实用**：首次启动自适应发现固定应用（默认上限 10）、自动隐藏失效空位、多屏程序坞、下载栈、文件拖拽打开/丢入回收站、托盘微信唤回、实时 DWM 窗口预览、`Alt+Space` 搜索与 `Alt+Tab` / `Alt+\`` 切换。

## 使用与恢复任务栏

- 解压便携版 ZIP（保留 `fonts` 文件夹）双击 **`macdock.exe`** 即可运行；单应用图标尺寸与替换可使用 **`IconTool.exe`**。
- 点击左上角菜单 → **退出程序坞**（关闭菜单栏时右键程序坞空白处）可正常恢复任务栏。
- 异常恢复任务栏：`.\macdock.exe --restore`
- 本地配置位于 `%APPDATA%\MacDock-Preview-V2\config.json`（[中文快速说明](docs/quick-start.zh-CN.txt) · [版本更新说明](docs/release-v50.0.md)）。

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
