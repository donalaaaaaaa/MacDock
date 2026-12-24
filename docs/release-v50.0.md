# MacDock V50.0 · GPU Liquid Glass Engine (Windows 11 x64)

## 简体中文

1. **全链路 Direct3D 11 + DirectComposition GPU 渲染引擎（提速 100×）**
   - 彻底移除程序坞每帧 ~10ms 的 CPU 软渲染与 `UpdateLayeredWindow` 整帧回传，改为 `WS_EX_NOREDIRECTIONBITMAP` + DXGI Flip-Sequential SwapChain + DirectComposition 零拷贝合成。
   - 新增 HLSL 实时液态玻璃着色器（`dock.hlsl`）：单次 DrawCall 完成解析 SDF 圆角、多层柔和外阴影、边缘色散折射、交互式鼠标液态透镜与高光边框；图标自动生成 GPU 硬件 Mipmap，任意倍率缩放无锯齿无闪烁，CPU 帧耗时降至 `< 0.1 ms`，稳跑 120–360Hz。
   - Genie 最小化/恢复动画全面切换为纯 GPU Direct3D 11 + 4× MSAA 管线，移除旧版 3000 行 CPU 软光栅路径与磁盘快照缓存。
2. **统一解析弹簧物理引擎（`anim.rs`）**
   - 全部动效升级为闭式阻尼谐振子解析解（临界阻尼 / 欠阻尼 / 过阻尼），在 60 / 120 / 144 / 240 / 360Hz 刷新率下轨迹完全一致，支持任意中途折返速度继承。
   - 新增图标按压弹性压缩回弹、拖拽速度感应摆动倾角、抛物线重力与落地挤压启动弹跳、灵动岛式平滑形变悬停标签胶囊。
3. **深度精简代码与文档（削减 > 50%）**
   - 移除桌面小组件、台前调度、雨雪特效、AI 用量监控、蓝牙外设电量轮询、旧版全屏启动台、窗口扇形预览及冗余更新脚本，保留核心程序坞、菜单栏、控制中心、Spotlight、Apps、Alt+Tab 切换器与窗口预览。

## English

1. **100% GPU Direct3D 11 + DirectComposition Renderer (~100× Lower CPU Frame Cost)**
   - Replaced per-frame ~10 ms CPU software rendering and `UpdateLayeredWindow` blits with zero-copy `WS_EX_NOREDIRECTIONBITMAP` + DXGI Flip-Sequential SwapChain + DirectComposition.
   - New HLSL Liquid Glass shaders (`dock.hlsl`) render analytical SDF rounded plates, soft drop shadows, chromatic bevel refraction, real-time cursor moving lens, and hardware-mipmapped icons in 2 GPU passes (`< 0.1 ms` CPU/frame, locked 120–360 Hz).
   - Streamlined Genie minimize/restore to pure GPU D3D11 + 4× MSAA with smooth S-curve funnel and mid-flight reversal.
2. **Unified Analytical Spring Physics Engine (`anim.rs`)**
   - Exact closed-form damped harmonic oscillators (refresh-rate invariant across 60–360 Hz) with velocity-preserving interruption for magnification, auto-hide, press squash/rebound, drag pendulum tilt, ballistic launch bounce, and morphing hover tooltips.
3. **Over 50% Leaner Codebase & Documentation**
   - Removed desktop widgets, Stage Manager, precipitation gimmicks, AI usage telemetry, wireless battery polling, duplicate launchers/previewers, and PowerShell self-updaters while keeping the full core macOS desktop experience.
