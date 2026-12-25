# MacDock v52.2 全维度架构调研与优化审计报告

> 审计基线：`d:\.gemini\MacDock`（分支 `codex/v49.2`，HEAD `90f072c`，v52.2）  
> 审计方式：严格只读源码静态分析 + 无头测试/渲染/微基准实测 + 实机常驻进程只读采样（未修改任何既有源码、测试、脚本与配置）  
> 证据标注规范：文中明确区分 `[代码确认事实]`、`[实测事实]` 与 `[待验证假设]`。

---

## 1. 执行摘要与基线画像

### 1.1 核心结论先行

MacDock v52.2 已完成全站 17 个 UI 表面的 D3D11 + DirectComposition GPU 管线迁移与 DirectWrite ClearType 文本引入，功能完整且视觉起点较高，但当前架构在以下四个方面存在明确的高收益优化空间：

1. **GPU 管线与视觉一致性**：`MenuBar` 在深灰底及 `over_app = true`（`alpha = 0xEB`）路径存在 ClearType 次像素彩边与 premultiplied alpha 越界 Bug；`Dock.png` 存在顶部阴影硬截断（`d > 28.0 * dpi`）与首二图标 `0.02 px` 接触重叠；`GpuSurface::TexCache` 存在单帧纹理超 384 张时同帧驱逐已入队纹理导致图元消失的隐患；`dock.hlsl` 与 `gpu_ui.hlsl` 存在 4 处玻璃视觉公式漂移，且仍有 4 个表面停留在旧版 GDI 2x 文本路径。
2. **运行时资源与后台开销**：常驻进程实测 `Threads = 93`、`Handles = 1104`、`PrivateMemorySize64 ≈ 174.7 MB`（`WorkingSet64 ≈ 62.5 MB` 系启动后自调 `K32EmptyWorkingSet` 换出页面所致）。主因是 `backdrop.rs` 创建了第二个独立 `ID3D11Device`（约占 40~50 个驱动线程与 ~50 MB 私有提交）、冷启动无条件预建 5 套 DXGI SwapChain 并串行执行 2 次全屏 `PrintWindow` 与 300 ms 同步等待，以及 `badges`/`music`/`shell-tiles` 高频新建/销毁 OS 线程。
3. **Windows 接管恢复与多屏稳定性边界**：`WM_ENDSESSION` 漏调 `win_takeover::restore_policies()`、`genie::SYSTEM_ANIM` 仅驻留内存无法随 `--restore` 恢复、`taskbar::HIDDEN/ORIGINAL` 为 `thread_local!` 导致后台线程 panic 或 `--restore` 破坏自动隐藏设置；`DockGpu` 设备丢失后未在当前帧重建自愈、`gfx::new_d3d()` 存在 WARP 永久锁死路径；`Flyout` 缺失 `WM_DPICHANGED` 且 4 大浮层硬编码主屏尺寸，`fullscreen_window()` 仅检测单一前台窗口；`TrayFly.recall` 通路断路。
4. **代码治理与 CI 门禁缺口**：前 8 大单文件合计 19,353 行（`dock.rs` 4426 行居首），全仓存在 18 对双向循环依赖、70+ 全局状态、543 处 `unsafe` 及约 900~1200 行废弃 CPU 玻璃死代码；`cargo clippy` 产生 175 处唯一告警（`bin` 目标含 21 条 `dead_code`，全目标去重 23 条）；`release.yml` 仅测 12 个模块前缀，跳过 24 个含测试模块与 `tests/cli_acceptance.rs`，且无日常 PR/Push CI 门禁。

### 1.2 实测主机环境与检查基线

- `[实测事实]` **主机硬件与系统**：Windows 11 家庭版 中文版 `10.0.26200`；CPU `Intel(R) Core(TM) i9-14900HX (32 LP)`；GPU `Intel(R) UHD Graphics (32.0.101.6790)` + `NVIDIA GeForce RTX 4060 Laptop GPU (32.0.16.2101)` + `GameViewer Virtual Display Adapter`；工具链 `rustc 1.101.0` / `cargo 1.101.0`。
- `[实测事实]` **测试套件 (`cargo test`)**：单元测试 `172 passed / 0 failed / 5 ignored`；集成验收 `tests/cli_acceptance.rs` `1 passed / 0 failed`。
- `[实测事实]` **静态检查 (`cargo clippy --all-targets -- -W clippy::all`)**：`bin "macdock"` 产生 144 条告警（含 21 条 `dead_code`），`test` 目标新增 32 条，去重后共 175 处唯一告警（全目标去重 `dead_code` 23 条，`chunks_exact_to_as_chunks` 54 处；原始日志含 2 条汇总行共 178 条 `^warning:` 行）。
- `[实测事实]` **常驻实例只读采样 (`macdock.exe`, PID 26020)**：`Threads = 93`、`Handles = 1104`、`WorkingSet64 = 65,540,096 B (~62.5 MB)`、`PrivateMemorySize64 = 183,193,600 B (~174.7 MB)`。
- `[实测事实]` **未运行 `scripts/bench_macdock.ps1` 说明**：`scripts/bench_macdock.ps1:31-35` 强制检查系统内无正在运行的 `macdock.exe`，且测试过程通过 `SendInput` 注入桌面键鼠负载并调用 `--restore` 清理环境。本机当前已有常驻 `macdock.exe`（PID 26020）服务桌面会话，为严格遵守只读、不干扰用户桌面环境约束，本轮未运行该端到端对比基准；相关前后交互功耗与帧时对比指标标记为“未运行，待在无常驻进程的干净桌面窗口期单独执行”。

---

## 2. 维度一：GPU 渲染管线与视觉/排版质量

### 2.1 三套独立 GPU 渲染管线现状

`[代码确认事实]` 全仓 UI 虽共享同一个全局 `ID3D11Device` 与互斥锁保护的立即上下文（`gfx::d3d` / `gfx::with_d3d`，`src/gfx.rs:2261-2299`），但高层管线分裂为三套独立封装，存在多处行为差异：

| 维度 | `GpuSurface` (`src/gpu_ui.rs`) | `DockGpu` (`src/dock_gpu.rs`) | `genie_gpu::Gpu` (`src/genie_gpu.rs`) |
| :--- | :--- | :--- | :--- |
| 着色器与管线共享 | `SHARED_PIPE` 全局复用 `Arc<Pipeline>` (`L1047`) | 每次 `DockGpu::build` 独立编译 `dock.hlsl` (`L219-400`) | 每次 `Gpu::new` 独立编译 `genie.hlsl` (`L108-188`) |
| DComp 设备复用 | `THREAD_DCOMP` 线程局部复用 (`L1050`) | 独立 `DCompositionCreateDevice` (`L230`) | 独立 `DCompositionCreateDevice` (`L125`) |
| SwapChain 参数 | `FLIP_SEQUENTIAL`, Buffer=2, 预乘 Alpha, `Present(0, 0)` | 同左 (`L226`) | 同左，另含 4x MSAA RT + `ResolveSubresource` (`L206`) |
| Resize 同步行为 | `DcompChain::resize` 跳过 `dcomp.Commit()` 等待 `Present` (`L1475-1486`) | `ensure_size` 每次改尺寸立即 `dcomp.Commit()` (`L459-468`) | `set_area` 重建 MSAA RT |
| 顶点缓冲区上限 | `ensure_vbuf` 动态倍增 (`L1335-1343`) | **固定 `MAX_QUADS = 512`，超限静默 `return` 丢图元** (`L30, L323, L597-599`) | 网格按需上传 |
| 设备丢失恢复 | 当前帧内重置并重绘一次 (`L2053-2069`) | 仅调用 `reset_d3d()` 后返回 `Err` (`L776-787`) | 仅重置全局设备并丢弃当前动画帧 (`L338-341`) |

此外，`[代码确认事实]` 全仓所有 SwapChain 均未启用 `DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT`（`gpu_ui.rs:1478`, `dock_gpu.rs:462`, `genie_gpu.rs:206`），维持 DXGI 默认 3 帧排队上限，仅依赖主循环 `DwmFlush` 做外部节拍对齐，高负载下可能引入 1~2 帧输入到显示的隐式队列延迟。

`[代码确认事实]` `src/backdrop.rs:451-547` 的动态背景捕获走「捕获设备 GPU `CopySubresourceRegion` -> `D3D11_USAGE_STAGING` 读回 CPU `Pixmap` -> `Dock::render_gpu` 中 `tiny_skia` 合成 (`src/dock.rs:3489-3522, 3588`) -> `DockGpu::sync_backdrop` `UpdateSubresource` 传回 UI 设备显存 (`src/dock_gpu.rs:474-517`)」往返，因隔离在独立捕获线程与 `MAX_WINDOWS = 8` 上限内，未阻塞 UI 线程但增加了内存带宽。

### 2.2 视觉截图核查与 `--bench` 异常指标归因

#### 2.2.1 10 张 `--verify-surfaces` 截图实测与代码定位
- `[实测事实]` **第一批 5 张（`Dock`、`MenuBar`、`Menu`、`ControlCenter`、`ControlCenterWifi`）**：圆角抗锯齿、1px 玻璃亮边与预乘透明整体干净，但暴露 3 个明确缺陷：
  1. **`MenuBar.png` 深灰底白字存在明显 ClearType 垂直次像素彩边（红橙/青蓝偏色）**：`[代码确认事实]` `MenuBar` (`src/menubar.rs:1704, 1716`)、`Menu` (`src/menu.rs:618, 832`) 与 `ControlCenter` (`src/flyout.rs:936, 955`) 使用同一条 ClearType 管线（`DWRITE_RENDERING_MODE_CLEARTYPE_NATURAL_SYMMETRIC` + `DWRITE_TEXTURE_CLEARTYPE_3x1` -> `ps_ui_ct`，`src/gpu_ui.hlsl:560-584`）。`ps_ui_ct` 在非 sRGB 的 `DXGI_FORMAT_B8G8R8A8_UNORM` 上直接做 `cov_light = 1.0 - pow(1.0 - cov, 1.55)`，未对 `R/G/B` 次像素通道色差做任何阻尼收敛。`MenuBar::render_offscreen_sample` (`src/menubar.rs:2068-2070`) 直接渲染在零纹理纯中性灰 `#1E1E1E` 上且画布为 `1920×45`（`42.6:1` 极宽幅），使 `R-B` 彩边在 17:1 高对比度中性灰下直接暴露（而 `Menu`/`ControlCenter` 的蓝紫渐变背景遮蔽了部分色边）。
  2. **`MenuBar` 运行时 `over_app = true` Premultiplied Alpha 越界 Bug**：`[代码确认事实]` `src/menubar.rs:1744, 1794` 在 `over_app == true` 时，`SolidBar` 背景写入 `alpha = 0xEB`（`0.9216 < 1.0`），但第 1794 行 `let solid_opaque = self.over_app || self.solid_mix >= 0.99;` 仍判定为不透明并走双源混合 `ps_ui_ct`。因 `ps_ui_ct` 假定目标 `dst_a == 1.0`，当 `dst_a < 1.0` 时（同理也发生在 `Flyouts` 圆角边缘及 `clip_fade` 区域），会写出 `out_r > out_a`，违反 `DXGI_ALPHA_MODE_PREMULTIPLIED` 约束并在 DWM 合成中引发色偏溢出。
  3. **`Dock.png` 顶部阴影裁切与首二图标重叠**：`[代码确认事实]` `dock_gpu::render_offscreen_dock` (`src/dock_gpu.rs:829, 916-943`) 使用 `760×160` 画布、`plate_pos = [130.0, 46.0]`、`plate_size = [500.0, 86.0]`、`dpi = 1.5`。`src/dock.hlsl:73` 的硬截断 `if (d > 28.0 * dpi) return float4(0, 0, 0, 0);` 在 `42.0 px` 处（即 `y = 4.0 px`）使 `sh_far ≈ 0.014` 阶跃归零形成顶部平直裁切感，底缘距画布底边仅 `28.0 px` 亦被画布硬截断；同时第 919-922 行图标按固定槽距 `76.0 px` 居中放大（未像 `Dock::frame` 那样累加相邻变宽偏移），`frames = 1` 时 `lens_x = 200.0`，第 1 图标右缘位于 `230.21 px`，第 2 图标左缘位于 `230.19 px`，实际发生 `0.02 px` 重叠。
- `[实测事实]` **第二批 5 张（`Settings`、`Launchpad`、`Spotlight`、`SysMon`、`Alert`）**：清晰度、对齐与玻璃质感良好，但存在 2 处测试覆盖与国际化盲区：
  1. **`Launchpad.png` 仅覆盖加载态**：`[实测事实]` 遥测 `cached_textures = 2`，截图仅展示“正在加载应用...”占位状态，未实际验证多列应用图标网格与分页滚动渲染。
  2. **`Alert.png` 英文硬编码**：`[代码确认事实]` `src/alert.rs:1045-1052`（`render_offscreen_sample`）直接硬编码 `"Lock Screen"` / `"Lock this PC now?"` / `"Lock"` / `"Cancel"`，未接入 `i18n`。

#### 2.2.2 `--bench` 异常指标精准归因
- `[代码确认事实]` **`Launchpad mean_ms = 1.156 ms` 远高于 `ControlCenter mean_ms = 0.258 ms`**：
  1. `bench_gpu_surface_frames` (`src/main.rs:1066-1077`) 每帧调用 `GpuSurface::render_offscreen`，末尾强制执行 `CopyResource` + `Map(D3D11_MAP_READ)` 同步回读 (`src/gpu_ui.rs:2148-2165`)。`Launchpad` 画布 `1120×720`（回读 `3.23 MB`/帧）是 `ControlCenter` `480×620`（`1.19 MB`/帧）的 **2.71 倍**。
  2. `ControlCenter` 基准 (`src/main.rs:1134, 1154`) 8 行纹理共用同一 Key `0xCC01`，而 `Launchpad` (`src/main.rs:1182, 1205`) 分配 24 个独立 Key `0xAA00 + idx` 且全开 `mipmap = true`，无法合批 (`gpu_ui.rs:475-479`)，触发 24 次 `PSSetShaderResources` 切换与 `Draw(6, ...)`，叠加全屏 `FrostedPanel` 与 `clip_fade`。
- `[代码确认事实]` **`Dock max_ms = 7.509 ms` / `Genie max_ms = 9.460 ms` 尖峰**：`render_offscreen_dock` (`src/dock_gpu.rs:994-1015`) 与 `render_offscreen_genie` (`src/genie_gpu.rs:535-551`) 在 `f = 0..118` 仅异步提交 `CopyResource`（压低了 `mean_ms` 至 `0.08~0.10 ms`），只在末帧 `f == 119` 调用 `Map(D3D11_MAP_READ)` 排空命令队列，同时第 0 帧包含驱动首次 `dock.hlsl` / `genie.hlsl` ISA JIT 编译与预置 `GenerateMips` 执行（二者的各自精确占比需按帧打点验证，属 `[待验证假设]`）。真实运行时 `genie_gpu::Gpu::release_buffers` (`src/genie_gpu.rs:360-374`) 在动画结束后立即释放 4x MSAA RT 并把交换链缩回 `1×1`，下次最小化大窗口重建 ~100 MB MSAA RT 时同样会触发首帧卡顿。

### 2.3 DirectWrite 文本、GDI 遗留路径与 `TexCache` 同帧驱逐隐患

- `[代码确认事实]` **GDI 2x 旧文本路径未彻底下线**：虽核心面板已用 DirectWrite，但 `Osd` (`src/osd.rs:277-290, 367-377`)、`Alert` (`src/alert.rs:424`)、`Snip` (`src/snip.rs:464, 514, 720`) 及 `Dock` tooltip/badge (`src/dock.rs:3022, 3059, 3328`) 仍在调用遗留 GDI `ANTIALIASED_QUALITY` 2x 下采样 (`gfx::panel_text` / `smooth_text` / `text_ex`，`src/gfx.rs:869-945`)，造成文本锐度不统一与双套缓存开销。
- `[代码确认事实]` **动画缩放文字发虚**：`dwrite.rs:188, 206` 固定 `GetPixelsPerDip = 1.0` 预缩放；`FrameOpts.scale != 1.0` 或 `layer_zoom.is_some()` 时，`gpu_ui.hlsl:462, 569` 切至 `smp_linear` 采样无 mipmap 文本纹理，边缘发虚。
- `[代码确认事实]` **`MAX_UI_TEX = 384` 同帧驱逐已入队纹理严重隐患**：`GpuSurface` 默认纹理上限为 384 (`src/gpu_ui.rs:36, 1528`)。在一帧绘制中，若页面纹理数超过 384（如 `Launchpad` 图标+标签超 192 项），后置控件调用 `TexCache::ensure` 会执行 `self.trim(self.cap.saturating_sub(1))` (`src/gpu_ui.rs:905`)，**将本帧前半段刚上传并已入队 `GpuDrawList` 的 `key_1` 提前从 `map` 中驱逐**；待 `execute_draw` 消费 `key_1` 时 `tex_cache.get_srv(key_1)` 返回 `None` 并 `continue` (`gpu_ui.rs:2395, 2426`)，导致页面前部文字/图标静默消失且每帧反复震荡。

### 2.4 Liquid Glass 跨管线漂移与采样/Mipmap 边界

`[代码确认事实]` 对比 `dock.hlsl`、`gpu_ui.hlsl` 与遗留 `gfx.rs`，存在 4 处显著不一致：

| 对比维度 | `src/dock.hlsl` | `src/gpu_ui.hlsl` | `src/gfx.rs` (遗留 CPU 参照) |
| :--- | :--- | :--- | :--- |
| 边缘色散 | 启用 `clamp(band*0.11, 0.9*dpi, 2.2*dpi)*e^3` (`L108`) | **已置零** `disp_uv = (0, 0)` (`L257`) | 启用 `min(band*0.022, 0.36)*smoothstep` (`L1975`) |
| 阴影衰减 | 指数衰减 `exp(-d/sig)` + **`d > 28*dpi` 硬截断** (`L65-74`) | 高斯衰减 `exp(-0.5*(d/sig)^2)` + 包络扩张 (`L154, 228-239`) | 3-pass box blur |
| 1px 亮边宽度 | `exp(-abs(d + 0.65*dpi) / (0.95*dpi))`（**随 DPI 变粗**，`L130`） | `exp(-pow((d + 0.65)/0.55, 2.0))`（**固定 1 物理像素**，`L310`） | `1.0 * px` 物理像素 (`L1822`) |
| Light/Dark 参数 | 依赖 `has_backdrop` + `tint_rgba` | `ClearLight glaze=0.78`, `ClearDark veil=0.30` (`L301-306`) | `ClearLight glaze=0.70`, `ClearDark veil=0.24` (`L1770-1778`) |

此外，`[代码确认事实]` `gpu_ui::TexCache::ensure` (`src/gpu_ui.rs:910`) 将 `MipLevels` 硬限制为 `3.min(max_mips)`（相对原图最多缩至 1/4），256 px 高分图标缩放到 `< 64 px` 时仍会出现轻度闪烁；`Ui::image` (`src/flyout.rs:1126-1151`) 在静态（CPU Lanczos-3 无 mip + `smp_point`）与动态（原图 + `GenerateMips`）间切换存在重传抖动；`genie.hlsl:27` 直接采样 `.rgb` 忽略 `.a`，在 4x MSAA 边缘若原窗口角部 RGB 非零则可能渗入轻微杂色。

### 2.5 维度一可执行优化建议

1. **[P0] 修复 `ps_ui_ct` 非不透明越界与 `MenuBar` ClearType 彩边**：两条修复路径存在效果差异——若仅将 `src/menubar.rs:1794` 的 `solid_opaque` 收紧为 `!self.over_app && self.solid_mix >= 0.99` 而不改动 `over_app` 底色 `0xEB`，在 `over_app == true && solid_mix < 0.5` 时会落入 `use_shadow = true` 并退回灰度阴影文本；若目标是在深色 `over_app` 栏保留 ClearType 锐利字形，则应直接将 `src/menubar.rs:1744` 的 `(0x1E, 0x1C, 0x1C, 0xEB)` 改为不透明 `0xFF`。同时，对确属 `dst_a < 1.0` 的圆角/淡出区禁止走双源混合并改走灰度 Mode 7，在 `src/gpu_ui.hlsl:560-584` 对次像素 RGB 覆盖率引入可调向灰度收敛混合（如 `0.35~0.45`）以抑制中性暗灰底红橙/青蓝彩边。改动范围：`menubar.rs`, `gpu_ui.hlsl`（复杂度：中）；前置依赖：无；风险：过度向灰度收敛会略降 100% DPI 物理 RGB 屏极小字号水平锐度，需在 100%/150%/200% DPI 实机对比调参。
2. **[P0] 修复 `TexCache` 同帧驱逐已入队纹理**：在 `src/gpu_ui.rs:885-976` 增加帧周期计数 `frame_tick`，禁止驱逐 `last_used == current_frame_tick` 的纹理，并在 `render()` 结束后再执行超限回收。改动范围：`gpu_ui.rs`（复杂度：低）；前置依赖：无；风险：单帧极大量异构图标时瞬时显存小幅上浮，帧末即释放。
3. **[P0] 修复 `Dock.png` 阴影裁切与首二图标重叠**：移除或柔化 `src/dock.hlsl:73` 的 `d > 28.0 * dpi` 硬截断；将 `src/dock_gpu.rs:829, 916-945` 离屏样张画布增至 `192 px` 高并按累加变宽排布替换固定 `76 px` 槽距。改动范围：`dock.hlsl`, `dock_gpu.rs`（复杂度：低）；前置依赖：无；风险：需确认运行时 Dock 主窗体上下留白同步覆盖最大阴影半径。
4. **[P1] 统一剩余 4 处 GDI 2x 文本表面至 DirectWrite**：将 `Osd`、`Alert`、`Snip` 及 `Dock` tooltip/badge 迁移至 `dwrite::measure_px` + `rasterize`（`dock.hlsl` 增设轻量灰度文本采样）。改动范围：`osd.rs`, `alert.rs`, `snip.rs`, `dock.rs`, `dock.hlsl`（复杂度：中）；前置依赖：P0-1；风险：行盒高度差 1~2 px 需重新核对垂直居中。
5. **[P1] 消除 `--bench` 测量失真与对齐 Liquid Glass 边缘锐度**：在 `src/main.rs:1066` / `dock_gpu.rs:994` / `genie_gpu.rs:535` 增加预热帧并拆分 `submit_us` 与 `readback_us`；移除 `DockGpu` 512 quad 硬上限改用动态扩容；`genie_gpu::Gpu::release_buffers` 增加 2~3 秒宽限防连点重复分配 ~100 MB MSAA RT；将 `dock.hlsl:130, 140` 1px 边缘高光改为物理像素级以对齐 `gpu_ui.hlsl`，并放宽 `TexCache` `MipLevels` 至完整 mip 链 `0`。改动范围：`main.rs`, `dock_gpu.rs`, `genie_gpu.rs`, `dock.hlsl`, `gpu_ui.rs`（复杂度：中）；前置依赖：无；风险：Genie 延迟释放多占 2~3 秒显存，需接入空闲清理。

---

## 3. 维度二：运行时性能、内存/VRAM、启动与轮询开销

### 3.1 常驻实测指标深度归因（PID 26020）

针对本轮实测的 `macdock.exe`（`Threads = 93`、`Handles = 1104`、`WorkingSet64 ≈ 62.5 MB`、`PrivateMemorySize64 ≈ 174.7 MB`），源码逐项归因如下：

1. **为什么 `Threads = 93`？**
   - `[代码确认事实]` **双 `ID3D11Device` 触发两套显卡驱动线程池**：`src/backdrop.rs:119` 调用 `gfx::new_d3d()` 创建了独立于 `gfx::d3d()` (`src/gfx.rs:2268-2280`) 的第二个 `ID3D11Device`。`src/genie_gpu.rs:114` 的作者注释已给出量化实证：`a second one cost ~50 MB and ~50 driver threads`。双设备叠加 Intel + NVIDIA UMD 驱动线程池即可占去 ~60+ 线程。
   - `[代码确认事实]` **默认常驻业务线程与系统线程池**：包括主 UI 线程（`src/main.rs:1250`，挂接 3 个 `SetWinEventHook`）、`net-watch`（`src/menubar.rs:215`，5 s 轮询）、`picker`（`src/picker.rs:904`）、`switcher` 2 个常驻线程（`src/switcher.rs:907, 981`，首次 Alt+Tab 后再增 `icon_loader` `L196` 与 `pacer` `L209`）、`clipboard`（`src/clipboard.rs:61`）、`win_takeover` 钩子线程（`src/win_takeover.rs:166`）、`glass-capture` 与 `capture-close`（`src/backdrop.rs:84, 170`），以及 `Direct3D11CaptureFramePool::CreateFreeThreaded` (`src/backdrop.rs:381`) 为最多 8 路捕获挂载的 WinRT `TppWorkerThread` 线程池。
2. **为什么 `PrivateMemorySize64 ≈ 174.7 MB` 而 `WorkingSet64 ≈ 62.5 MB`？**
   - `[代码确认事实]` **自清 WorkingSet 制造的低内存假象**：`win_takeover::start` (`src/win_takeover.rs:178`) 在启动后调用 `reclaim_async()` -> `trim_self_working_set()` (`L922, L930`) 对自身执行 `K32EmptyWorkingSet`。这把约 110 MB 已提交私有页强制换出工作集，但虚拟私有提交并未减少，反而会诱发后续访问时的软页面错误。
   - `[代码确认事实]` **私有提交核心构成**：第二 D3D11 设备驱动堆与线程栈（~40~60 MB）；启动即无条件预建的 5 套 DXGI SwapChain + DComp 管线（`DockGpu`、`Genie`、`MenuBar`、`Picker`、`Switcher`，后三者即使从未使用也长期驻留）；WGC 捕获双纹理池 + staging 回读缓冲；多层 CPU 缓存（Dock `IconCache` 12 MB、`glass`/`wall_strip`/`behind` 背景条 ~8~12 MB、`dwrite::DW_MASKS` 4 MB、`gfx::RENDERED` 3 MB、`flyout::SCALED` 3 MB、`launchpad::CATALOG` 前 12 个常驻图标）。各堆精确字节占比需通过 VMMap/WPA 实机拆解确认（`[待验证假设]`）。
3. **为什么 `Handles = 1104`？**
   - `[代码确认事实]` 双 D3D11/DXGI 设备内核句柄、5~6 条 SwapChain/DComp 句柄、最多 8 路跨进程 `GraphicsCaptureSession` + `FramePool` 句柄、常驻线程句柄、GDI/HWND/钩子/注册表句柄共同推高至 ~1100。

### 3.2 `--verify-surfaces` 异常指标归因

- `[代码确认事实]` **`Dock last_cpu_us = 12862 us`**：在 `verify_surfaces_cli` (`src/main.rs:949`) 中，`Dock` 是**第一个**执行离屏渲染的表面。`render_offscreen_dock` (`src/dock_gpu.rs:854-1015`) 在循环前上传 6 张图标并排队 6 次 `GenerateMips`，随后计时器 `t0` (`L915`) 包裹整帧绘制与 `f + 1 == frames` 末帧同步 `Map(D3D11_MAP_READ)` (`L1015`)。该值实际计入了“冷 GPU 唤醒 + `dock.hlsl` JIT + 6 次 Mipmap 计算 + 同步回读等待”，而非真实运行态 CPU 提交耗时（在 `verify_surfaces_cli` 首位预热后预期可回落至 `1500~3000 us`，`[待验证假设]`）。
- `[代码确认事实]` **`SysMon cached_textures = 45` / `Settings = 29` / `ControlCenter = 22`**：无字形图集（Glyph Atlas），`Ui::smooth_label` / `glyph` / `mark` (`src/flyout.rs:914-1053`) 对每段独立文本（含动态百分比、MB 数值、进程名）以 `text_tex_key` (`src/gpu_ui.rs:139-147`) 单独生成一张 `ID3D11Texture2D` + `SRV`，因此单帧面板卡片即对应几十张独立纹理与批次切换。

### 3.3 冷启动阻塞与无条件预建资源

- `[代码确认事实]` **冷启动串行两次全屏 `PrintWindow` 与 300 ms 同步阻塞**：`src/main.rs:1286-1312` 按序执行：`Genie::new()` -> `MenuBar::load_frost()` 调用 `gfx::wallpaper()` 触发**第一次**全屏 `PrintWindow(Progman)`（`src/gfx.rs:321, 480-529`，注释实测 ~40 ms，并派生 900 ms 延时线程）-> `Dock::load_frost()` 调用 `gfx::wallpaper_band()` 分配整屏 DIB 并触发**第二次**全屏 `PrintWindow(Progman)`（`src/gfx.rs:384-455`，未复用刚截好的桌面快照）-> `dock.refresh(true)` 对全部固定应用同步 `shell::icon(256)` 并以 `sleep(5ms)` 阻塞等待 `"shell-tiles"` 线程最多 **300 ms** (`src/dock.rs:1767, 4305`)。
- `[代码确认事实]` **未使用功能仍预建资源 + `Picker` 62.5 Hz 空转**：`main.rs:1286, 1314, 1330` 启动即创建 `Genie`、`Switcher`、`Picker` 的线程与 `GpuSurface`/`Gpu`（SwapChain + DComp）。且 `Picker` 窗口展开处于 `open == 1.0 && !closing` 静止态时，`src/picker.rs:981-985` 仍通过 `MsgWaitForMultipleObjectsEx(None, 16, ...)` 每 **16 ms**（~62.5 Hz）唤醒轮询一次，未能阻塞在 `GetMessageW` 上。

### 3.4 后台裸线程风暴、高开销系统调用与缓存问题

- `[代码确认事实]` **周期性新建/销毁 OS 线程（Thread Churn）**：
  - `Dock` 未读角标 (`src/dock.rs:1119, 1983-1992` + `src/badges.rs:179-258`)：每 **3 s** 新建 `"toasts"` 线程、加载 `winsqlite3`、打开并查询 `wpndatabase.db`，未检查文件 `mtime`/`size` 是否改变。
  - `Dock` 媒体胶囊 (`src/dock.rs:1123, 1901-1925, 4177` + `src/music.rs:61-75, 199-243`)：每 **2.4 s** 新建 `"dock-wing-media"` 线程（`CoInitializeEx(MTA)`），内部以 `sleep(6ms)` 自旋等待 WinRT 异步状态，且**即使歌曲未变**每次都重新解码 `Thumbnail` 缩放至 256 px。
  - `Dock` 桌面瓷贴 (`src/dock.rs:4278-4326`)：每 **28 s** 新建 `"shell-tiles"` 线程（`CoInitializeEx(STA)`）。
  - `MenuBar` 网络监控 (`src/menubar.rs:215-230`)：每 **5 s** 轮询 WinRT `NetworkInformation`（未用 `NetworkStatusChanged` 事件）；`win_takeover` (`src/win_takeover.rs:217-240`) 每 **60 s** 建线程扫全进程。
- `[代码确认事实]` **`ControlCenter` 与 `SysMon` 打开期高开销轮询**：
  - `ControlCenter` (`src/fly_cc.rs:410, 444-480`) 打开时每 **2 s** 派生 3 个临时线程，其中 `sysctl::brightness()` (`src/sysctl.rs:46-76`) 每次新建 `IWbemLocator` + `ConnectServer("root\\wmi")` + 执行 WMI 查询（`IWbemServices` 未缓存复用）；蓝牙页 `bt_paired()` (`src/sysctl.rs:457-488`) 注释标明阻塞 100~300 ms；`opened()` 的 `monitors()` DDC/CI 查询每台显示器阻塞 ~40 ms。
  - `SysMonFlyout` (`src/fly_sysmon.rs:65-73`) 每 **1.5 s** 在 **UI 线程同步调用** `win_takeover::system_snapshot()` (`src/win_takeover.rs:990-1050`)，执行 `CreateToolhelp32Snapshot` 并对 150~300 个进程逐个 `OpenProcess` + `K32GetProcessMemoryInfo`，阻塞主界面消息泵。
- `[代码确认事实]` **其他模块表现**：`clipboard.rs` (`L85-131`) 采用 `AddClipboardFormatListener` 事件驱动，空闲 0 唤醒；`tray.rs` 仅在打开期间挂接 500 ms 置顶定时器，但开关面板时 `broadcast()` 会全量 `EnumWindows`；`wechat.rs` 无后台轮询，按需查找。
- `[代码确认事实]` **缓存复杂度、指针键与整表清空**：
  - `TexCache::trim` (`src/gpu_ui.rs:875-883`) 与 `DockGpu::trim_cache` (`src/dock_gpu.rs:780-788`) 采用 $O(N)$ 全表 `min_by_key` 扫描，文件内已实现的 `LruTracker` (`src/gpu_ui.rs:979-1015`) 仅用于单元测试未接入生产。
  - `dock.rs:3737, 3841, 3930, 3983` 直接用 `Rc::as_ptr`/`Pixmap::data().as_ptr()`/`Arc::as_ptr` 作纹理缓存 Key，且 `WingCache` (`src/dock_wings.rs:230-302`) 仅存单槽左右图元，鼠标滑过胶囊按钮时持续销毁并分配新地址，在 `DockGpu.textures` 中不断产生孤儿纹理。`gpu_ui::premul_pixmap_key` (`src/gpu_ui.rs:124-136`) 同样混入 `d.as_ptr()`。
  - `dwrite::DW_MEASURED`/`DW_MASKS`、`gfx::RENDERED`、`flyout::TEX_SIZES`、`spotlight::FILE_ICONS`、`shell::Shell::procs` 触顶均整表 `.clear()`，且 `flyout::release_closed_panels` (`src/flyout.rs:141-155`) 未触发 `dwrite::clear_caches()`。
  - 全仓**无磁盘图标缓存**，重启后所有固定应用与 `Launchpad` / `Spotlight` 目录需重新通过 Shell/WIC/双次 `DrawIconEx` 提取；活跃桌面下 `Dock` 每 `700~900 ms` 执行一次 `EnumWindows` (`src/shell.rs:582-698`)，虽已注册 `RegisterShellHookWindow` 却未以事件替代高频全量轮询。

### 3.5 维度二可执行优化建议

1. **[P0] 消除 `backdrop.rs` 第二个 `ID3D11Device`**：将 `capture_device()` 改为复用 `gfx::d3d()`，但需注意隐藏线程锁与设备恢复约束——`backdrop.rs:410`（`CreateFreeThreaded` 回调）与 `L471-485`（`Captures::read`）当前未持 `gfx::D3D_CTX_LOCK` 且仅在新建 worker 时检查 `GetDeviceRemovedReason()`。若并入全局 `gfx::d3d()`，必须：(a) 在确认 `WGC::Close()` 无死锁（规避 `backdrop.rs:79-81` 注释的 `hang.log` 风险）后再合并，或通过隔离/降级 `live_glass` 兜底；(b) 让 `backdrop` 订阅 `gfx` 设备代数并在 `P0-8` `reset_d3d()` 后重建 `Captures`，同时避免长时持 `D3D_CTX_LOCK` 阻塞主 UI 帧。预期收益：线程数降 **40~50 个**，私有提交降 **45~60 MB**，句柄减 **200+**。改动范围：`backdrop.rs`, `gfx.rs`（复杂度：中）；前置依赖：验证 Win11 `WGC::Close()` 无死锁及与 `P0-8` 联动；风险：锁粒度控制不当或遗漏设备代数同步会拖慢 UI 帧或导致采集停滞。
2. **[P0] 合并后台裸线程风暴并改为事件/变更驱动**：SMTC 改用 `SessionsChanged`/`MediaPropertiesChanged`（取消 2.4 s 轮询与 6 ms 自旋，或至少在元数据未变时不解码封面）；`badges` 查询前检查 `wpndatabase.db` + `-wal` 的 `mtime`/`len`；将 `toasts`、`shell-tiles`、`win_takeover` 扫描及 `desktop_shot` 清理收敛至单一持久化低频 Worker。改动范围：`dock.rs`, `music.rs`, `badges.rs`, `gfx.rs`, `win_takeover.rs`（复杂度：中）；风险：极少数播放器 SMTC 事件延迟可加 15 s 轻量比对兜底。
3. **[P0] 懒加载 `Picker`/`Switcher`/`Genie` GPU 资源并消除 `Picker` 16 ms 空转**：延迟至首次悬停预览 / Alt+Tab / 最小化时再建 `GpuSurface`/`Gpu` 与工作线；`Picker` 静止态恢复阻塞 `GetMessageW`。预期收益：冷启动提速 **40~80 ms**，私有提交降 **15~25 MB**，句柄减 ~100。改动范围：`main.rs`, `picker.rs`, `switcher.rs`, `genie.rs`, `genie_gpu.rs`（复杂度：中）；风险：首次打开增加 5~15 ms 一次性建链耗时。
4. **[P0] 冷启动共享桌面抓拍、异步 `shell-tiles` 并停止自清 WorkingSet**：`wallpaper_band` 复用 `MenuBar` 刚截取的 `DESKTOP_SHOT` 消除第二次全屏 `PrintWindow`；`Dock::start()` 中 `shell_tiles` 改为异步投递首帧；移除 `win_takeover::reclaim_now()` 中对自身进程调用 `K32EmptyWorkingSet`。预期收益：冷启动首帧提前 **100~350 ms**，减少软缺页。改动范围：`gfx.rs`, `dock.rs`, `win_takeover.rs`（复杂度：低~中）；风险：极低。
5. **[P1] 接入 $O(1)$ LRU、稳定纹理 Key 与固定槽位文本复用**：将 `TexCache` / `DockGpu` 换为双向链表 $O(1)$ LRU（移除死代码 `LruTracker`）；`Dock` 图标/角标/`WingCache`/Tooltip 改用语义/固定槽位 Key 配合 `update_texture_rgba` 原地更新；动态数字文本引入静态标签与动态数字拆分或轻量字形图集。预期收益：动态面板纹理数降 **50%~80%**，消除胶囊悬停孤儿纹理。改动范围：`gpu_ui.rs`, `dock_gpu.rs`, `dock.rs`, `flyout.rs`, `menubar.rs`（复杂度：中~高）；风险：需保障 `update_existing` 尺寸变更时安全回退重分配。
6. **[P1] 异步化 `SysMon` 快照与复用 `ControlCenter` WMI 连接**：将 `system_snapshot()` 移出 UI 线程至后台线程（进阶可改 `NtQuerySystemInformation` 一次获取）；`sysctl::wmi()` 缓存 `IWbemServices`，探测无内建亮度调节后停止 2 s 重试。改动范围：`fly_sysmon.rs`, `win_takeover.rs`, `sysctl.rs`, `fly_cc.rs`（复杂度：中）；风险：低。
7. **[P2] 增加版本化磁盘图标缓存、面板关后同步清理 `dwrite` 及 `ShellHook` 驱动刷新**：持久化缩放后图标至 `%APPDATA%\MacDock-Preview-V2\icon-cache\`（带失效哈希与上限控制），`Launchpad`/`Spotlight` 目录增设 `mtime` 校验；`release_closed_panels` 同步修剪 `dwrite` 缓存；利用已注册的 `ShellHook` 降低 `Dock::refresh` 定时 `EnumWindows` 频率至 3~5 s 兜底。改动范围：`dock.rs`, `shell.rs`, `launchpad.rs`, `spotlight.rs`, `flyout.rs`, `dwrite.rs`（复杂度：中）；风险：需防范极少数 UWP 窗口未发 `ShellHook` 时的兜底同步延迟。

---

## 4. 维度三：Windows 系统接管、多屏/高 DPI 与稳定性边界

### 4.1 原生接管残留与异常退出恢复缺口

- `[代码确认事实]` **`WM_ENDSESSION` 漏恢复注册表策略**：`src/dock.rs:301-304` 响应关机/注销时仅调用 `taskbar::restore(false)` 与 `genie::restore_system_animation()`，**遗漏 `win_takeover::restore_policies()`**，导致注销或关机重启后 5 项 HKCU 接管策略（禁用 PrtSc 截图、禁用小组件、禁用搜索网络建议、禁用原生截图协议，`src/win_takeover.rs:542-586`）残留生效。
- `[代码确认事实]` **`genie::SYSTEM_ANIM` 仅驻留内存**：`src/genie.rs:82, 126-168` 将原 `SPI_SETANIMATION` (`iMinAnimate`) 保存在进程内存 `LazyLock<Mutex<Option<i32>>>` 中。若进程被强杀或 SEH 崩溃，即使用户运行 `macdock --restore` (`src/main.rs:1238-1243`)，新进程中 `SYSTEM_ANIM` 为 `None`，系统最小化/最大化动画将永久处于关闭状态。
- `[代码确认事实]` **`taskbar::HIDDEN` / `ORIGINAL` 为 `thread_local!`，导致跨线程 panic 与 `--restore` 损坏用户设置**：`src/taskbar.rs:17-21, 146-184` 将任务栏原始状态存放在 TLS。后台线程触发 panic hook (`src/main.rs:1244-1251`) 或独立执行 `--restore` 时，读取到的 `ORIGINAL` 均为 `0`，`restore(true)` 会强制把 `ABM_SETSTATE` 覆写为 `0`，破坏原本启用 Windows “自动隐藏任务栏”（`ABS_AUTOHIDE`）的用户偏好。
- `[代码确认事实]` **退出直接 `TerminateProcess` 与其它恢复边界**：`src/main.rs:1445-1448` 与 `Cargo.toml:90` 开启 `panic = "abort"` 且正常退出时调用 `TerminateProcess(GetCurrentProcess(), 0)`；`dock::reserve()` (`src/dock.rs:1182-1193`) 未检查 `SHAppBarMessage(ABM_NEW)` 返回值（对比 `menubar.rs:744-746` 检查了返回值），在受限环境注册失败后仍置 `self.appbar = true` 永不重试。
- `[代码确认事实]` **进程清扫缺少 Windows 会话隔离与误杀边界**：`win_takeover::enum_processes()` (`src/win_takeover.rs:854-920`) 未调用 `ProcessIdToSessionId` 过滤非当前会话进程；每 60 s 无条件 `TerminateProcess` `ScreenClippingHost.exe`，对 `SnippingTool.exe`/`ScreenSketch.exe` 仅检查直接 `pid_has_visible_window`，若 UWP 窗体托管于 `ApplicationFrameHost.exe` 或临时最小化存在误杀风险；对 `explorer.exe` 调用 `K32EmptyWorkingSet` 易诱发文件对话框卡顿。

### 4.2 多屏、混合 DPI、负坐标与全屏检测边界

- `[代码确认事实]` **已做对的基线**：`src/display.rs:16-94` 正确使用 `GetDpiForMonitor(..., MDT_EFFECTIVE_DPI)` 并覆盖负坐标与混合 DPI 单元测试；`Dock` (`src/dock.rs:845-875, 1152-1166, 3335-3395`) 基于 `self.display.rect` 定位、边缘唤醒及 `dropfiles` 命中区在负坐标屏幕均可正常工作；`build.rs:90-108` 正确嵌入 `PerMonitorV2` 清单与 `SegmentHeap`。
- `[代码确认事实]` **`Flyout` 全面缺失多屏与混合 DPI 适配**：
  1. `Flyout::wndproc` (`src/flyout.rs:1510-1546`) 未响应 `WM_DPICHANGED` 与 `WM_DISPLAYCHANGE`。`Settings` 窗口（`WS_EX_APPWINDOW`，支持用户拖拽跨屏，`L1862-1870`）跨不同缩放比屏幕拖动时因 `WS_EX_NOREDIRECTIONBITMAP` 自绘且未更新 `self.dpi`，物理尺寸会按原屏 DPI 畸变。
  2. `main.rs:313, 341, 368, 804` 与 `flyout.rs:1572-1579, 2205-2216, 2317-2332` 中，仅 `Notifications` 与 `Apps` 实现了 `centered_work_area()` 使用 `cursor_work_area()`；**`Spotlight`、`Clipboard`、`SysMon`、`Settings` 全部退回 `GetSystemMetrics(SM_CXSCREEN/SM_CYSCREEN)` 与主屏 `SPI_GETWORKAREA`**，`ControlCenter` 与 `Notices` 同样硬编码 `SM_CXSCREEN`。在副屏或混合 DPI 环境下唤醒这 4 个面板，会始终错弹在主屏中央并按主屏 DPI 渲染。
- `[代码确认事实]` **`fullscreen_window()` 单前台窗口缺陷**：`src/main.rs:845-875` 仅判定单个 `GetForegroundWindow()`。当副屏全屏播放视频（`secondary_docks` 开启）而用户点击主屏窗口时，副屏 Dock 会错误弹出遮挡全屏画面。
- `[代码确认事实]` **`Snip` 跨屏边界**：`src/snip.rs:344-366, 475-505` 采用跨全虚拟桌面单窗体，未响应 `WM_DPICHANGED`，跨混合 DPI 屏幕框选时尺寸胶囊与边框像素会随鼠标所在屏幕 `scale` 在过界瞬间跳变；GDI `BitBlt` 在混合 DPI + HDR 双屏上是否存在缩放偏移或过曝属 `[待验证假设]`。

### 4.3 GPU 设备丢失恢复不对称与 WARP 降级锁死

- `[代码确认事实]` **`DockGpu` 设备丢失后黑屏隐患**：`DockGpu::finish_and_present` (`src/dock_gpu.rs:776-789`) 捕获 `DXGI_ERROR_DEVICE_REMOVED`/`RESET` 后仅重置 `gfx::reset_d3d()` 并返回 `Err`，但 `Dock::render_gpu` (`src/dock.rs:4002`) 直接 `let _ = ...` 丢弃错误，且动画结束会将 `awake` 置 `false` (`L3108`)。若 TDR 发生于空闲前最后一帧，Dock 将持续黑屏/消失直至下次鼠标唤醒；`ensure_size` (`src/dock.rs:3588`) 返回 `Err` 时亦直接跳过绘制。
- `[代码确认事实]` **WARP 软件光栅永久锁死**：`gfx::new_d3d()` (`src/gfx.rs:2309-2338`) 在显卡驱动热更新或 TDR 短暂不可用窗口期内创建硬件设备失败会静默回退 `D3D_DRIVER_TYPE_WARP` 并永久缓存于全局 `D3D_DEV`（因 WARP 设备 `GetDeviceRemovedReason()` 恒返回 `S_OK`），导致整个会话永久退化为纯 CPU 光栅化。
- `[代码确认事实]` **辅助表面忽略 `gpu.generation()`**：`Flyout`/`Menu`/`Snip` 会感知 `gpu.generation()` 重传背景模糊，但 `Picker` (`src/picker.rs:703`)、`Switcher` (`src/switcher.rs:519`)、`OSD` (`src/osd.rs:335`) 与 `Alert` 未检测代数变化，设备重建后背景模糊丢失；`GpuSurface::blur_backdrop` (`src/gpu_ui.rs:1901-1904`) 在检测到 `stale` 时仅清理并返回 `false`，未自动重建重模糊。`backdrop.rs:725-737` 在 WGC 超过 `MAX_RESTARTS` 次重启后永久降级静态壁纸（其在 `CopySubresourceRegion` 静默失败时的退出/卡死行为需实机模拟 TDR 验证，`[待验证假设]`）。

### 4.4 全局钩子、Win32 消息安全与微信/托盘边界

- `[代码确认事实]` **双 `WH_KEYBOARD_LL` 超时摘除与重入风险**：`win_takeover.rs:284-298, 466-525` 与 `switcher.rs:750-812, 980-990` 各自挂接独立低级键盘钩子；`win_takeover::kb_proc` 在同步回调内调 5 次 `GetAsyncKeyState` 并直接 `SendInput` (`send_mask_key`) 重入输入链。高负载下触发 `LowLevelHooksTimeout` 会被系统静默摘除且无重挂自愈机制；关闭开关时也未卸载钩子。此外，非 `uiAccess` 进程受 UIPI 限制，焦点在管理员窗口时钩子与 `keybd_event` 退回原生（具体退化表现可在提权终端窗口前验证，`[待验证假设]`）。
- `[代码确认事实]` **`PostThreadMessageW` 模态丢消息**：`win_takeover::post_action` (`src/win_takeover.rs:304`) 与 `alert::post` (`src/alert.rs:97`) 向主线程投递 `hwnd = NULL` 线程消息，在系统拖拽或原生模态菜单循环中会被 Windows 静默丢弃；`menu.rs:256-560` 嵌套循环期间主循环 `EVENTS` 队列暂停消费易引发积压爆发。
- `[代码确认事实]` **托盘寄生与 `TrayFly.recall` 断路 Bug**：
  - `src/main.rs:177-186` 在首次召回最小化到托盘的微信时因 `tray::LAST_RESTORE` 为 `None` 而打开 `Extra::Tray` 面板，但 `src/fly_tray.rs:106-112, 162-171` 中设计好的自动召回字段 `TrayFly.recall: Option<wechat::Session>` **全仓没有任何地方赋过值**（固定为 `None`），导致首次点击 Dock 微信只能手动在托盘面板再点一次；
  - `src/tray.rs:4-8, 79, 118-137` 通过 `Shell_TrayWnd` + `TaskbarCreated` 劫持托盘（硬编码豁免 `lively.exe`），若 MacDock 在托盘面板开启期间崩溃，不会补发第二轮 `TaskbarCreated` 归还图标。

### 4.5 维度三可执行优化建议

1. **[P0] 补全 `DockGpu` 设备丢失自愈与禁止 WARP 永久锁死**：`Dock::render_gpu` 捕获 `finish_and_present`/`ensure_size` 错误时立即重建 `self.gpu` 并重绘（单帧限重试 1 次防死循环）；`gfx::d3d()` 若当前设备为 WARP，在重建或 `WM_DISPLAYCHANGE` 时重新探测硬件设备；`blur_backdrop` 处理 `stale` 自动重试；`Picker`/`Switcher`/`OSD`/`Alert` 同步监听 `gpu.generation()`；若联动 `P0-4` 合并 `backdrop.rs` 设备，须同步让 `backdrop` 订阅设备代数并在 `reset_d3d()` 后重建 `Captures`。改动范围：`dock.rs`, `dock_gpu.rs`, `gfx.rs`, `gpu_ui.rs`, `picker.rs`, `switcher.rs`, `osd.rs`, `alert.rs`（复杂度：中）；前置依赖：无（若与 `P0-4` 并行需联合校验设备重置时序）。
2. **[P0] 完善异常恢复、状态持久化与退出契约**：`dock.rs` 的 `WM_ENDSESSION` 补充 `win_takeover::restore_policies()`；将 `taskbar` 原 `ABM_GETSTATE` 与 `genie` 原 `iMinAnimate` 原子落盘至 `win_policy_backup.json` 供 `--restore` 与跨线程 panic hook 正确恢复，禁止非主线程 panic 覆写 `ORIGINAL = 0`；`dock::reserve()` 校验 `SHAppBarMessage(ABM_NEW)` 返回值。改动范围：`taskbar.rs`, `genie.rs`, `win_takeover.rs`, `dock.rs`, `main.rs`（复杂度：低~中）；风险：注意兼容旧版备份 JSON 格式。
3. **[P0] `Flyout` 多屏居中与 `WM_DPICHANGED` 动态重排**：`Flyout::wndproc` 响应 `WM_DPICHANGED` 更新 `self.dpi` 并重算几何/重新采样 Backdrop；`Spotlight`、`Clipboard`、`SysMon`、`Settings` 及 `ControlCenter`/`Notices` 全部切换至 `display::cursor_work_area()` / `work_at()`，替代 `SM_CXSCREEN` 与主屏 `SPI_GETWORKAREA`。改动范围：`flyout.rs`, `main.rs`, `spotlight.rs`, `clipboard.rs`, `fly_sysmon.rs`, `fly_settings.rs`（复杂度：中）；风险：跨屏拖动 `Settings` 需防范 `SetWindowPos` 引发递归 `WM_DPICHANGED`。
4. **[P1] 加固 `WH_KEYBOARD_LL` 并替换 `PostThreadMessageW`**：将 `SendInput` (`send_mask_key`) 剥离 `kb_proc` 同步回调改为异步通道投递，关闭接管选项时卸载钩子；`win_takeover` 与 `alert` 改向常驻隐藏 `HWND` `PostMessageW`。改动范围：`win_takeover.rs`, `switcher.rs`, `alert.rs`, `main.rs`（复杂度：中）；风险：需严格验证异步掩码键时序防止误触开始菜单。
5. **[P1] 升级多屏独立全屏检测、修复 `TrayFly.recall` 断路并隔离进程会话**：将 `fullscreen_window()` 升级为按显示器 Z-order 检测各自顶部全屏窗口；`main.rs` 打开微信召回托盘时注入 `TrayFly::new_recall(session)` 恢复自动点击拉起，panic hook 若托盘宿主曾开启则异步发 `TaskbarCreated` 归还图标；`win_takeover::enum_processes()` 增加 `ProcessIdToSessionId` 过滤，对 `ScreenSketch`/`ScreenClippingHost` 放宽窗口宿主校验并减少对 `explorer.exe` 无条件换出工作集。改动范围：`main.rs`, `dock.rs`, `fly_tray.rs`, `tray.rs`, `win_takeover.rs`（复杂度：低~中）。

---

## 5. 维度四：代码结构治理、大文件拆分与跨模块耦合

### 5.1 全仓规模分布与超大单文件切分

- `[代码确认事实]` 全仓 `src/` 共 45 个文件（42 个 `.rs` + 3 个 `.hlsl`），超 1000 行的 `.rs` 文件达 **16 个**，前 8 大文件合计 **19,353 行**（`4426 + 2930 + 2677 + 2495 + 2381 + 1608 + 1450 + 1386`）：`dock.rs`（4426）、`flyout.rs`（2930）、`gpu_ui.rs`（2677）、`menubar.rs`（2495）、`gfx.rs`（2381）、`fly_cc.rs`（1608）、`main.rs`（1450）、`win_takeover.rs`（1386）。此外 `picker.rs` (1242)、`alert.rs` (1201)、`shell.rs` (1198)、`apps.rs` (1173)、`sysctl.rs` (1149)、`switcher.rs` (1112)、`dock_gpu.rs` (1065)、`badges.rs` (1000) 均破千行。
- `[代码确认事实]` `src/dock_groups.rs`（237 行）并非孤立文件，它通过 `src/dock.rs:7-8` 的 `#[path = "dock_groups.rs"] mod groups;` 隐式挂载；但其第 174-237 行把 `pub(super) fn owner` 放在 `#[cfg(test)] mod tests` 之后，触发 Clippy `items_after_test_module` 告警。
- `[代码确认事实]` **建议模块化拆分边界**：
  - `src/dock.rs` -> `src/dock/{mod, item, groups, icon_cache, layout_physics, context_menu, tiles_worker}.rs`
  - `src/flyout.rs` -> `src/flyout/{content, ui, panel, transition, samples}.rs`（移除 `UiTarget::Cpu`）
  - `src/gpu_ui.rs` + `dock_gpu.rs` + `genie_gpu.rs` -> 抽取公共 `src/gpu_core/{dcomp, draw_list, tex_cache, telemetry}.rs`
  - `src/gfx.rs` -> 清理死代码后拆分为 `d3d_shared.rs`、`wallpaper.rs`、`image_io.rs`、`font_gdi.rs`
  - `src/menubar.rs` -> 抽离 `menubar_native.rs` / `system_power.rs`（原生 `HMENU` UIA 抓取、提权关机与开机自启注册表）
  - `src/fly_cc.rs` -> `src/cc/{state, main_page, pages, widgets}.rs`
  - `src/main.rs` -> 抽离 `app.rs` 与 `cli_bench.rs`
  - `src/win_takeover.rs` -> `hotkey_hook.rs`、`policy_guard.rs`、`proc_monitor.rs`

### 5.2 跨模块循环依赖、全局状态与反向耦合

- `[代码确认事实]` **11 模块反向耦合 `crate::push(Ev)`**：`src/main.rs:62-92` 定义中心 `Ev` 与 TLS `EVENTS`，被 `flyout.rs` (17 处)、`menubar.rs` (11 处)、`fly_settings.rs` (10 处)、`alert.rs` (9 处) 等 11 个模块直接反向调用。典型不一致：`fly_cc`/`fly_tray`/`fly_sysmon` 均通过 `flyout::Cmd` 返回指令，而 `src/fly_settings.rs:527-577` 绕过 `Cmd` 直接 `crate::push(Ev::Settings)`，导致设置页无法脱离主事件循环单测。
- `[代码确认事实]` **70+ 全局状态与 18 对双向循环依赖**：全仓 28 个模块持有 70+ 个 `thread_local!` / `LazyLock` / `Mutex` / `Atomic`；跨模块引用存在 **18 对双向循环依赖**——包括 `flyout` 与 `apps`/`badges`/`clipboard`/`fly_cc`/`fly_settings`/`fly_sysmon`/`fly_tray`/`launchpad`/`spotlight` 构成的 **9 对放射型循环**（注意：将 `render_offscreen_samples` 迁出 `flyout.rs` 即可打破其中 5 对即 `fly_cc`/`badges`/`clipboard`/`fly_sysmon`/`fly_settings`；`#[cfg(test)]`（`src/flyout.rs:2887-2888`）实例化了 `apps` 与 `spotlight`；实际生产路径对面板的直接反向依赖仅剩 2 处：`src/flyout.rs:150` 的 `crate::launchpad::trim_icons()` 与 `src/flyout.rs:1703, 2017` 的 `crate::fly_tray::MenuWatch`，需通过事件/回调或特质抽象解耦）、**5 对渲染基础设施循环**（`dwrite <-> gfx`, `flyout <-> gfx`, `genie <-> genie_gpu`, `gfx <-> shell`, `config <-> shell`）以及 **4 对业务/窗口循环**（`alert <-> dock`, `dock <-> dropfiles`, `launchpad <-> shell`, `taskbar <-> tray`）。`gfx`（入度 24）、`shell`（21）、`i18n`（20）成为重度枢纽。

### 5.3 死代码清理与 `Cargo.toml` 特性裁剪

- `[代码确认事实]` **`bin` 目标 21 条 `dead_code` 告警（全目标去重 23 条）与约 900~1200 行遗留 CPU 死路径**：
  - `src/gfx.rs`（11 条，13 个符号）：`Surface::{pixmap, present, present_alpha}`、`set_alpha`、`blur_clamped`、`box_h_clamped`、`box_v_clamped`、`panel_sheen`、`panel_glass`、`dock_edge`、`plate_edge`、`dock_glass`、`lens` 等旧 `UpdateLayeredWindow` 与 CPU 玻璃渲染已全面被 HLSL 取代，仅在 `flyout.rs:2080-2114`、`menu.rs:661-695` 与 `#[cfg(test)]` 中保留调用。
  - `src/gpu_ui.rs`（7 条，14 个符号）：`PlateStyle::SnipDim`、`GpuDrawList::{vertex_count, batch_count, plate_count}`、`CachedTex::tex`、`TexCache::{is_empty, update_existing}`、`LruTracker` 及其 4 个方法（只测不用）、`GpuSurface::{cached_textures_len, update_texture_rgba}`。
  - 其余 3 条：`Flyout::raise`、`BarOpt::HideMenus`、`SnipOverlay::open`。
  - 未触发告警的隐蔽死路径：`src/flyout.rs:257-264` 约 25 处运行时零触达的 `UiTarget::Cpu` 与 `CardCache` 分支（其中 `flyout::snapshot_glass` 仍被 `src/apps.rs:1120` 单元测试调用）；另有 10 处显式 `#[allow(dead_code)]`（`anim.rs` 占 6 处）。
- `[代码确认事实]` **`Cargo.toml` 冗余特性**：`Cargo.toml:14-83` 为 `windows = "0.58"` 启用了 68 个 features，经全仓静态检索有 **5 个 features 零直接引用**：`Win32_NetworkManagement_IpHelper`、`Win32_NetworkManagement_Ndis`、`Win32_Graphics_GdiPlus`、`Win32_UI_Controls_Dialogs`、`Win32_System_Kernel`，另 `Win32_System_Time` 在 `src/` 中未直接导入（`GetLocalTime`/`GetSystemTime` 走 `SystemInformation`）。`[待验证假设]` 移除上述 5~6 个 features 需实跑 `cargo check` 确认无间接子类型传递依赖。

### 5.4 `unsafe` 边界、测试盲区与 CI 门禁缺口

- `[代码确认事实]` **543 处 `unsafe` 分散（21 个 `unsafe fn` + 47 个 `unsafe extern` + 6 个 `unsafe impl/trait` + 469 个 `unsafe {}`，已排除注释与字符串字面量）**：集中在 `dock.rs` (61)、`sysctl.rs` (59)、`gfx.rs` (40)、`shell.rs` (34)、`menubar.rs` (28) 等；突出风险在于 `badges.rs:188-210`（`winsqlite3.dll` 8 次 `f!` 展开，L198）与 `sysctl.rs:697-713`（`wlanapi.dll` 9 次 `sym!` 展开，L699）使用无显式类型注解的裸 `std::mem::transmute` 绑定 C-ABI 函数指针，触发 17 条 Clippy `missing_transmute_annotations` 告警（注：`sysctl.rs:198-245` `powrprof.dll` 已有显式变量类型注解未触发该告警，但动态 `LoadLibraryW + transmute` 封装治理建议仍保留）；以及 12 个窗口模块各自重复 `RegisterClassW`/`CreateWindowExW`/`wndproc` 样板。
- `[代码确认事实]` **5 个模块零单元测试**：`main.rs`、`taskbar.rs`、`dropfiles.rs`、`fly_settings.rs`、`fly_sysmon.rs` 均无任何 `#[test]`。
- `[代码确认事实]` **CI 门禁严重缺口**：`.github/workflows/release.yml:27` 仅在发版 tag 时运行，无日常 `push`/`pull_request` 工作流；且其 `cargo test` 仅指定 **12 个模块前缀**（`anim:: config:: dock:: dock_wings:: alert:: snip:: badges:: genie:: shell:: music:: apps:: launchpad::`），**完全跳过了 `gpu_ui`、`dock_gpu`、`genie_gpu`、`flyout`、`fly_cc`、`menubar`、`menu`、`gfx`、`dwrite`、`win_takeover`、`picker`、`switcher` 等 24 个含测试模块以及 `tests/cli_acceptance.rs`**，也未运行 `clippy` 与 `fmt`。

### 5.5 维度四可执行优化建议

1. **[P0] 建立全量 CI 门禁与清理 Clippy 基线**：新增 `.github/workflows/ci.yml`（`push`/`pull_request`），运行全量 `cargo test --lib`（仅跳过依赖特定本地软件的 5 个 probe 用例）、`tests/cli_acceptance.rs`（`[待验证假设]` 需确认无硬件 GPU Runner 上 WARP 回退可通过）与 `cargo clippy --all-targets -- -W clippy::all`；补齐 17 处 `transmute` 注解并修正 `dock_groups.rs` `items_after_test_module`。改动范围：`.github/workflows/`, `badges.rs`, `sysctl.rs`, `dock_groups.rs`（复杂度：低）。
2. **[P0] 清除 `gfx.rs` / `flyout.rs` 遗留 CPU 渲染死代码**：删除或隔离 `gfx.rs` 13 个 CPU `Surface::present*` / `panel_glass` / `dock_glass` / `lens` 死符号；裁剪 `flyout::Ui` 移除 `UiTarget::Cpu` 与 `CardCache`（需同步迁移依赖 `flyout::snapshot_glass` 的 `src/apps.rs:1120` 单元测试）；清理 `PlateStyle::SnipDim` / `BarOpt::HideMenus` / `SnipOverlay::open` / `Flyout::raise`。改动范围：`gfx.rs`, `flyout.rs`, `apps.rs`, `menu.rs`, `menubar.rs`, `snip.rs`, `gpu_ui.rs`（复杂度：中）；风险：原测 `panel_glass` / `snapshot_glass` 的单元测试需迁至 `GpuSurface::new_offscreen`。
3. **[P1] 抽取统一 `gpu_core` 并拆分 `dock.rs` / `win_takeover.rs` / `gfx.rs`**：合并三套重复 DComp/SwapChain 样板为 `gpu_core`；拆分 `dock.rs` (4426 行) 为 7 个子模块、拆分 `win_takeover.rs` 为 3 个子模块、拆分 `gfx.rs` 并把 `Font` 独立至 `font_gdi.rs` 断开 `dwrite <-> gfx` 循环。改动范围：`gpu_ui.rs`, `dock_gpu.rs`, `genie_gpu.rs`, `dock.rs`, `win_takeover.rs`, `gfx.rs`, `dwrite.rs`（复杂度：中~高）；风险：拆分 `gpu_core` 后需 `--bench` 复核帧耗时不回退。
4. **[P1] 解耦 `flyout` 9 对循环依赖与裁剪 `Cargo.toml` 特性**：`fly_settings.rs` 改用 `flyout::Cmd` 返回指令消除 10 处 `crate::push`；将 `render_offscreen_samples` 迁出 `flyout.rs` 至 `cli_bench.rs` 打破 `fly_cc`/`badges`/`clipboard`/`fly_sysmon`/`fly_settings` 5 对循环（同步清理或迁移 `src/flyout.rs:2887-2888` 测试对 `apps`/`spotlight` 的实例化），再通过事件/回调或特质抽象解耦仅存的 2 处生产路径直接反向依赖——`src/flyout.rs:150`（`launchpad::trim_icons()`）与 `src/flyout.rs:1703, 2017`（`fly_tray::MenuWatch`）；验证并移除 `Cargo.toml` 5~6 个冗余 `windows` features。改动范围：`flyout.rs`, `fly_settings.rs`, `launchpad.rs`, `fly_tray.rs`, `main.rs`, `Cargo.toml`（复杂度：中）。
5. **[P2] 收口动态 DLL FFI 封装、优雅退出信号与补齐零测模块单测**：封装 `winsqlite3`/`wlanapi`/`powrprof` 安全 FFI wrapper，统一 Win32 窗口注册薄包装，引入线程停止信号替代 `TerminateProcess` 强杀（保留超时兜底），为 `taskbar`/`dropfiles`/`fly_settings`/`fly_sysmon` 补齐逻辑单测。改动范围：`badges.rs`, `sysctl.rs`, `main.rs` 及 4 个无测模块（复杂度：高）。

---

## 6. 综合优化路线图与优先级矩阵

建议按三个阶段推进落地，避免大范围并发重耦合重构引发回归：

- **Stage 1（P0 · 止血、正确性与确定性高收益）**：优先解决显性视觉与稳定性 Bug（ClearType 彩边/越界、`TexCache` 同帧驱逐、`Dock.png` 裁切重叠、`DockGpu` 设备丢失自愈与 WARP 锁死、`WM_ENDSESSION`/崩溃恢复落盘、`Flyout` 多屏/DPI 居中），同步落地 `backdrop.rs` 单设备合并、后台裸线程合并、冷启动共享抓拍与 CI 门禁补全。
- **Stage 2（P1 · 管线统一、VRAM 降耗与热路径异步化）**：统一剩余 4 表面至 DirectWrite 与 $O(1)$ LRU + 语义纹理键，抽取公共 `gpu_core`、对齐 `dock.hlsl`/`gpu_ui.hlsl` 玻璃锐度、拆分 `dock.rs`/`win_takeover.rs`/`gfx.rs` 并解耦 `flyout` 循环依赖，同时完成 `SysMon`/`ControlCenter` 异步化、钩子剥离 `SendInput` 与多屏独立全屏检测。
- **Stage 3（P2 · 结构精雕与长期可维护性）**：落盘版本化图标缓存、`ShellHook` 驱动降频轮询、`SwapChain` Waitable Latency 对象接入、收口动态 DLL `unsafe` 边界与优雅退出信号、补齐 5 个空白模块单元测试。

| 编号 | 维度 | 优化项摘要 | 预期收益 | 改动范围与复杂度 | 前置依赖 | 潜在破坏性/回归风险 |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **P0-1** | 维一 | 修复 `ps_ui_ct` 非不透明越界（`0xEB` 改 `0xFF` 保 ClearType 或收紧 `solid_opaque`）与中性灰彩边阻尼 | 消除 `MenuBar` 彩边与 DWM 预乘色偏溢出 | `menubar.rs`, `gpu_ui.hlsl`（中） | 无 | 仅收紧 `solid_opaque` 会退回灰度阴影；收敛系数过高降 100% 屏锐度 |
| **P0-2** | 维一 | `TexCache` 同帧固定保护，禁止驱逐本帧已入队纹理 | 彻底杜绝大列表页前序图元静默消失 | `gpu_ui.rs`（低） | 无 | 极端单帧超 384 张纹理瞬时多占少量显存，帧末即回收 |
| **P0-3** | 维一 | 修复 `dock.hlsl` 阴影硬截断与 `Dock.png` 累加变宽布局 | 消除顶部阴影平直裁切与首二图标 0.02px 重叠 | `dock.hlsl`, `dock_gpu.rs`（低） | 无 | 需核对运行态 Dock 主窗体上下留白覆盖最大阴影半径 |
| **P0-4** | 维二 | 消除 `backdrop.rs` 第二 `ID3D11Device`，在解决锁与设备代数后复用 `gfx::d3d()` | **线程 -40~50，私有内存 -45~60 MB，句柄 -200+** | `backdrop.rs`, `gfx.rs`（中） | 确认 `hang.log` (`WGC::Close`) 无死锁 + `P0-8` 代数订阅 | 未持 `D3D_CTX_LOCK` 或长持锁将引发竞态/拖慢 UI 帧率 |
| **P0-5** | 维二 | SMTC/网络改事件驱动、`badges` 查 mtime，合并后台裸线程至单 Worker | 消除每 2.4s/3s/28s OS 线程抖动与无效 WIC/SQLite I/O | `dock.rs`, `music.rs`, `badges.rs`, `gfx.rs`, `win_takeover.rs`（中） | 无 | 极少数播放器 SMTC 事件延迟需留 15s 低频兜底 |
| **P0-6** | 维二 | 懒加载 `Picker`/`Switcher`/`Genie` GPU 资源，取消 `Picker` 16ms 空转 | 启动 -40~80 ms，私有内存 -15~25 MB，消除 62.5Hz 唤醒 | `main.rs`, `picker.rs`, `switcher.rs`, `genie*.rs`（中） | 无 | 首次触发增加 5~15 ms 一次性建链耗时 |
| **P0-7** | 维二 | 冷启动共享桌面 `PrintWindow`、异步 `shell-tiles`、停止自清 WorkingSet | 冷启动首帧提前 **100~350 ms**，减少软缺页 | `gfx.rs`, `dock.rs`, `win_takeover.rs`（低~中） | 无 | 极低 |
| **P0-8** | 维三 | 补全 `DockGpu` 设备丢失当帧自愈，禁止 `gfx::new_d3d` 永久锁死 WARP，并协同 `backdrop` 代数重建 | 消除 TDR/驱动更新/RDP 后 Dock 黑屏与软件光栅卡死 | `dock.rs`, `dock_gpu.rs`, `gfx.rs`, `gpu_ui.rs` 等 8 文件（中） | 若与 `P0-4` 并行需联合校验 `Captures` 重建 | 单帧重建限重试 1 次防 TDR 恢复期内死循环 |
| **P0-9** | 维三 | `WM_ENDSESSION` 恢复策略、`taskbar`/`genie` 原值落盘及校验 `ABM_NEW` | 解决强杀/崩溃/关机后动画永关、自动隐藏丢失与策略残留 | `taskbar.rs`, `genie.rs`, `win_takeover.rs`, `dock.rs`（低~中） | 无 | 兼容旧版 `win_policy_backup.json` |
| **P0-10** | 维三 | `Flyout` 响应 `WM_DPICHANGED` 且 4 大浮层改用 `cursor_work_area()` | 解决副屏/负坐标/混合 DPI 浮层错弹主屏与拖拽畸变 | `flyout.rs`, `main.rs`, `spotlight.rs`, `clipboard.rs`, `fly_sysmon.rs`, `fly_settings.rs`（中） | 无 | 跨屏拖拽 `Settings` 防 `SetWindowPos` 递归 DPI 振荡 |
| **P0-11** | 维四 | 补全 `ci.yml` 全量单测+Clippy 门禁，清除 13 个 CPU 死符号与 `UiTarget::Cpu` | 拦截 24 个漏测模块回归，删减 **~900~1200 行**死代码 | `.github/workflows/`, `gfx.rs`, `flyout.rs`, `apps.rs`, `menu.rs` 等（中） | 无 | 原测 CPU 玻璃与 `apps.rs:1120` (`snapshot_glass`) 须迁至 GPU 断言 |
| **P1-1** | 维一 | `Osd`/`Alert`/`Snip`/`Dock` tooltip 统一迁至 DirectWrite | 统一字体清晰度，省去 GDI 2x 光栅与双缓存 | `osd.rs`, `alert.rs`, `snip.rs`, `dock.rs`, `dock.hlsl`（中） | P0-1 | 1~2px 行高差需微调居中坐标 |
| **P1-2** | 维一/二 | 修正 `--bench` 冷预热与拆解读回计时，移除 `DockGpu` 512 quad 限制 | 遥测真实反映渲染耗时，消除 Dock 多图标截断风险 | `main.rs`, `dock_gpu.rs`, `genie_gpu.rs`（中） | 无 | Genie 延迟 2~3s 释放 MSAA 需挂接空闲回收 |
| **P1-3** | 维一 | 对齐 `dock.hlsl` 1px 玻璃边缘锐度与放宽 `TexCache` Mip 链至 `0` | 修复高 DPI Dock 边线过粗与小图标缩放闪烁 | `dock.hlsl`, `gpu_ui.rs`（低） | 无 | 极小 |
| **P1-4** | 维二 | 生产接入 $O(1)$ 双向链表 LRU、修复 Dock 指针键孤儿残留与文本槽复用 | 动态界面纹理数降 **50%~80%**，消除悬停显存抖动 | `gpu_ui.rs`, `dock_gpu.rs`, `dock.rs`, `flyout.rs`（中~高） | 无 | `update_texture_rgba` 尺寸变更须回退重分配 |
| **P1-5** | 维二 | `SysMon` 快照异步移出 UI 线程，`ControlCenter` 缓存 WMI 连接/短路无面板查询 | 消除 `SysMon` 1.5s UI 卡顿与每 2s 跨进程 WMI 重连 | `fly_sysmon.rs`, `win_takeover.rs`, `sysctl.rs`, `fly_cc.rs`（中） | 无 | 低 |
| **P1-6** | 维三 | 剥离 `WH_KEYBOARD_LL` 内 `SendInput`，`PostThreadMessageW` 改 `PostMessageW` | 消除系统钩子超时摘除与模态循环丢热键/弹窗问题 | `win_takeover.rs`, `switcher.rs`, `alert.rs`, `main.rs`（中） | 无 | 异步发掩码键须严测 `Win` 键释放防偶发弹开始菜单 |
| **P1-7** | 维三 | 多屏独立全屏检测、修复 `TrayFly.recall` 断路、进程扫描加 Session 隔离 | 副屏全屏不再被遮，一键微信托盘召回生效，消跨会话误杀 | `main.rs`, `fly_tray.rs`, `tray.rs`, `win_takeover.rs`（低~中） | 无 | 链接 `ProcessIdToSessionId`；多屏枚举复用 `Refresh` 节拍 |
| **P1-8** | 维四 | 抽取 `gpu_core`，拆分 `dock.rs`/`win_takeover.rs`/`gfx.rs`，迁出 `samples` 破 5 对循环并解耦 `flyout` 生产反向依赖 | 消除 9+ 对循环依赖（含生产仅存 `flyout.rs:150` 与 `1703, 2017`）与 3 份 DComp 重复，单文件降至 <800 行 | `gpu_ui.rs`, `dock*.rs`, `genie_gpu.rs`, `gfx.rs`, `flyout.rs`, `launchpad.rs`, `fly_tray.rs`, `fly_settings.rs`（中~高） | P0-11 | 重构后需跑 `--bench` 与全量 `cli_acceptance` 校验 |
| **P1-9** | 维四 | `Cargo.toml` 裁剪 5~6 个冗余 `windows` features | 缩短干净与增量编译时间 | `Cargo.toml`（低） | 无 | 需在 `gnu` 与 `msvc` 双工具链编译验证 |
| **P2-1** | 维一 | 为 `SwapChain` 接入 `WAITABLE_OBJECT` 并设帧延迟上限 1 | 锁定高刷屏输入到显示 1 帧极低延迟 | `gpu_ui.rs`, `dock_gpu.rs`（中~高） | 审查主循环调度 | 需实测混合刷新率多屏 `ResizeBuffers` 稳定性 |
| **P2-2** | 维二 | 本地版本化图标磁盘缓存、`Launchpad`/`Spotlight` 目录 `mtime` 校验及 `ShellHook` 降频 | 冷启动与首开面板提速 **50%~70%**，空闲 `EnumWindows` -75% | `dock.rs`, `shell.rs`, `launchpad.rs`, `spotlight.rs`（中） | 无 | 磁盘缓存需包含 `icon_overrides` 失效键与 32MB 上限 |
| **P2-3** | 维二 | `Flyout` 关后同步清理 `dwrite` 缓存、避免各 LRU 整表 `clear()` | 降低闲置 CPU 堆 ~4~7 MB，消除清表后重光栅毛刺 | `flyout.rs`, `dwrite.rs`, `gfx.rs`, `shell.rs`（低） | 无 | 极低 |
| **P2-4** | 维三 | 消除 `menu.rs` 模态期间事件堆积与 `Snip` 跨混合 DPI 尺寸跳变 | 提升长开右键菜单稳定性与跨屏截图一致感 | `menu.rs`, `snip.rs`（低~中） | 无 | 模态循环须屏蔽会破坏焦点的窗口事件 |
| **P2-5** | 维四 | 封装动态 DLL FFI、统一窗口注册薄封装、可控退出替代 `TerminateProcess` 并补齐 5 个空白模块单测 | 收口 543 处 `unsafe`，消除强杀残留风险与补全测试覆盖 | `badges.rs`, `sysctl.rs`, `main.rs` 及 5 个无测模块（高） | P1-8 | 线程 join 超时需保留强制退兜底以免拖慢退出 |

---

## 7. 实测与静态检查附录

### 7.1 测试、Clippy 与常驻进程快照摘要
- `cargo test`：`172 passed; 0 failed; 5 ignored`（单元测试）；`tests/cli_acceptance.rs`：`1 passed; 0 failed`。
- `cargo clippy --all-targets -- -W clippy::all`：`bin "macdock"` 144 条（含 21 条 `dead_code`），`test` 新增 32 条，去重后 **175 处**唯一告警（主要构成：`chunks_exact_to_as_chunks` 54 处、全目标去重 `dead_code` 23 条（`bin` 目标 21 条）、`too_many_arguments` 18 处、`missing_transmute_annotations` 17 处、`field_reassign_with_default` 15 处、`type_complexity` 8 处）。
- 常驻 `macdock.exe` (PID 26020)：`Threads = 93`、`Handles = 1104`、`WorkingSet64 = 65,540,096 B (~62.5 MB)`、`PrivateMemorySize64 = 183,193,600 B (~174.7 MB)`。

### 7.2 `--verify-surfaces` 完整遥测数据（18 个输出面）

| Surface | Backend | Frames | `last_cpu_us` | `size_px` | `cached_textures` |
| :--- | :--- | :---: | :---: | :---: | :---: |
| `Alert` | `d3d11_dcomp` | 1 | 1046 | `540 × 363` | 5 |
| `Clipboard` | `d3d11_dcomp` | 1 | 1058 | `690 × 258` | 4 |
| `ControlCenter` | `d3d11_dcomp` | 1 | 1386 | `552 × 613` | 22 |
| `ControlCenterWifi` | `d3d11_dcomp` | 1 | 1123 | `552 × 507` | 16 |
| `Dock` | `d3d11_dcomp` | 1 | **12862** | `760 × 160` | 6 |
| `Genie` | `d3d11_dcomp` | 1 | 859 | `480 × 360` | 1 |
| `Launchpad` | `d3d11_dcomp` | 1 | 2312 | `1319 × 762` | 2 |
| `Menu` | `d3d11_dcomp` | 1 | 980 | `420 × 245` | 7 |
| `MenuBar` | `d3d11_dcomp` | 1 | 989 | `1920 × 45` | 13 |
| `Notifications` | `d3d11_dcomp` | 1 | 972 | `597 × 279` | 5 |
| `Osd` | `d3d11_dcomp` | 1 | 949 | `372 × 108` | 2 |
| `Picker` | `d3d11_dcomp` | 1 | 871 | `726 × 339` | 4 |
| `Settings` | `d3d11_dcomp` | 1 | 2521 | `780 × 1215` | 29 |
| `Snip` | `d3d11_dcomp` | 1 | 681 | `640 × 400` | 2 |
| `Spotlight` | `d3d11_dcomp` | 1 | 1384 | `1029 × 351` | 6 |
| `Switcher` | `d3d11_dcomp` | 1 | 1032 | `804 × 360` | 5 |
| `SysMon` | `d3d11_dcomp` | 1 | 2543 | `750 × 1023` | **45** |
| `Tray` | `d3d11_dcomp` | 1 | 691 | `417 × 154` | 2 |

### 7.3 `--bench` Release 版 120 帧/表面完整遥测数据

| Surface | Backend | Frames | `gpu_textures` | `mean_ms` | `p50_ms` | `p95_ms` | `max_ms` |
| :--- | :--- | :---: | :---: | :---: | :---: | :---: | :---: |
| `Dock` | `d3d11_dcomp` | 120 | 6 | 0.102 | 0.028 | 0.108 | **7.509** |
| `Genie` | `d3d11_dcomp` | 120 | 1 | 0.082 | 0.002 | 0.013 | **9.460** |
| `MenuBar` | `d3d11_dcomp` | 120 | 1 | 0.084 | 0.073 | 0.102 | 0.643 |
| `ControlCenter` | `d3d11_dcomp` | 120 | 1 | 0.258 | 0.238 | 0.329 | 0.894 |
| `Launchpad` | `d3d11_dcomp` | 120 | 24 | **1.156** | 1.112 | 1.339 | 3.522 |
| `Osd` | `d3d11_dcomp` | 120 | 2 | 0.057 | 0.050 | 0.062 | 0.586 |
| `Alert` | `d3d11_dcomp` | 120 | 5 | 0.158 | 0.147 | 0.170 | 1.086 |
| `Snip` | `d3d11_dcomp` | 120 | 1 | 0.624 | 0.595 | 0.740 | 1.811 |

### 7.4 视觉截图抽查记录与桌面交互基准未运行声明
- **第一批（5 张：`Dock.png`, `MenuBar.png`, `Menu.png`, `ControlCenter.png`, `ControlCenterWifi.png`）**：圆角、1px 亮边与预乘透明干净；`MenuBar.png` 深灰底白字可见 ClearType 垂直次像素彩边；`Dock.png` 顶部阴影有微弱平直裁切感，且左侧第 1 放大蓝图标与第 2 绿图标紧贴零间距（代码实算重叠 `0.02 px`）。
- **第二批（5 张：`Settings.png`, `Launchpad.png`, `Spotlight.png`, `SysMon.png`, `Alert.png`）**：ClearType、玻璃质感与对齐良好；`Launchpad.png` 仅展示“正在加载应用...”加载态（`cached_textures: 2`），未覆盖图标网格渲染；`Alert.png` 存在硬编码英文文案（`src/alert.rs:1045-1052`）。
- **`scripts/bench_macdock.ps1` 未运行说明**：该脚本要求关闭所有 `macdock.exe` 并使用 `SendInput` + `--restore` 干扰桌面会话；因本机存在正在使用的常驻实例（PID 26020），本轮严格遵守只读不干扰约束未予运行，相关端到端空闲/交互功耗前后对比指标待后续在干净桌面窗口期单独补测。
