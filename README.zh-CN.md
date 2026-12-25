[English](README.md) | **简体中文**

# MacDock · Windows 11 原生 GPU 液态玻璃程序坞

![Windows 11](https://img.shields.io/badge/Windows-11%20x64-0078D4?logo=windows11&logoColor=white)
![Rust](https://img.shields.io/badge/Rust-Native-CE422B?logo=rust&logoColor=white)
![Direct3D 11](https://img.shields.io/badge/Renderer-Direct3D%2011%20%2B%20DirectComposition-6E4FB8)
[![License: MIT](https://img.shields.io/badge/License-MIT-34C759)](LICENSE)

面向 Windows 11 的轻量级原生 Rust macOS 风格桌面程序坞，集成顶部菜单栏、控制中心、纯 GPU 神奇效果、Spotlight 搜索、应用抽屉与 `Alt+Tab` 切换器。

<p align="center"><img src="docs/cover.png" alt="MacDock · Windows 桌面，从未如此优雅" width="600"></p>

## 核心优化特性（V51.4）

- **底部翼胶囊宽屏自适应留白与零晃动锚定（`dock_wings.rs`）**：
  - 左侧音乐胶囊与右侧快捷操作胶囊改为锚定主 Dock 静息边缘并自适应放宽间距（主流屏静息约 `44–56 DIP`，悬停放大主 Dock 时两翼 0 像素晃动），内部按钮与胶囊半圆端帽严格同心，胶囊间隙保持 100% 点击穿透。
- **纯 Rust 液态玻璃原生确认框（`alert.rs`），全仓零 `MessageBoxW`**：
  - 全仓 8 处 Windows 原生 `MessageBoxW` 弹窗（锁屏、退出程序坞、关闭窗口、重启/关机等）与回收站清空确认框全部替换为自适应浅/深清透液态玻璃弹窗，支持 `Esc`/`Tab`/`Enter` 键盘操作并在关闭后立即归还工作集内存（闲置 0 字节显存）。
- **纯 Rust 零常驻内存原生区域截屏（`snip.rs`）+ `Win+Shift+S` / `ScreenClippingHost.exe` 接管**：
  - 右翼截图键与 `Win+Shift+S` 直接使用原生 144Hz 脏矩形 `BitBlt` 框选遮罩（支持 `Enter` 截当前整屏、`Esc` 取消），松手同步写入 24bpp `CF_DIB` 剪贴板并后台通过 WIC 无损保存 PNG 至 `Pictures\Screenshots`，弹出液态玻璃完成提示后立即归还内存；安全回收 `ScreenClippingHost.exe`。
- **右上角 Apple macOS 26 Tahoe 清透液态玻璃（V51.3）**：
  - 控制中心主页与通知中心升级为无外层灰框的独立悬浮液态玻璃卡片，彻底消除旧版深灰磨砂遮挡；自动检测底层亮暗背景切换深色/亮白墨水，亮底滑块高对比描边，后台托盘自动对白色/黑色单色模板图标反色（扬声器、电池、OpenAI、点阵等在任意背景均锐利清晰）。
- **通知中心真·一键清理与单条/分组删除**：
  - 「清除全部」持久化过滤、推进未读角标基准时间、后台同步 Windows `UserNotificationListener` 并即时消除 Dock 红点角标；单条与分组通知支持右上角悬浮 `×` 及左滑持久化清除。
- **恢复底部程序坞两侧液态玻璃音乐播放与锁屏胶囊（`dock_wings.rs`）**：
  - 底部主 Dock 左侧恢复音乐播放控制胶囊（上一首 / 播放暂停 / 下一首，支持原生音乐封面与歌名展开、无原生会话时自动回退系统媒体键），右侧恢复快捷操作胶囊（显示桌面 / 截图 / 锁屏确认），通过 `SetWindowRgn` 精确合并三胶囊命中区保持 100% 间隙与上方穿透；同步修复控制中心媒体读取回退后台 MTA 线程并在底部快捷栏补充「锁屏」。
- **Apple 风格清透光学液态玻璃程序坞（Clear Liquid Glass）+ 无方框透明应用图标（V51.1–V51.2）**：
  - 彻底移除传统奶白磨砂亚克力预模糊与 720×240 错位裁剪，改为仅针对程序坞边缘的 1:1 原生分辨率壁纸条带 + 实时窗口无损合成，GPU 着色器在中心保持清澈通透、仅在圆弧倒角处做真实单调光学折射、RGB 色散、方向性菲涅耳玻璃边缘高光与柔和接地投影，让程序坞如清澈水滴玻璃般贴合桌面，同时默认关闭图标方框底板（`IconTiles: false`）。
  - **顶部菜单栏去重**：移除与 Wi-Fi 功能重复的控制中心双开关图标，仅保留 Wi-Fi 按钮作为控制中心入口（含点击与 `Win+A` 高亮锚定）。
  - **跨进程点击穿透修复**：将 D3D11 + DirectComposition 视觉层拆分为独立 `WS_EX_LAYERED | WS_EX_TRANSPARENT` 渲染窗口，输入命中窗口严格贴合可见程序坞底板区域，彻底修复程序坞上方透明预留区拦截其他应用输入框与按钮点击的问题；同时加固 `WH_KEYBOARD_LL` 钩子防止锁屏/UAC 后 Win 键状态残留。
  - **高清系统托盘图标 & 全中文界面**：托盘图标按原生 `HICON` 尺寸提取并以 `SM_CXSMICON` 整数像素对齐绘制；顶部菜单栏、系统菜单、设置面板、剪贴板与内存监视器全面补齐简体中文文案。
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
- 本地配置位于 `%APPDATA%\MacDock-Preview-V2\config.json`（[中文快速说明](docs/quick-start.zh-CN.txt) · [版本更新说明](docs/release-v51.4.md)）。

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
