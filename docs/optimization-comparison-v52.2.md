# MacDock v52.2 全量优化前后对比与本机更新记录

> 基线版本：`90f072c`（v52.2，2026-12-25 13:47 构建）  
> 优化后版本：`927cfb0`（分支 `codex/v49.2`，包含 P0-1..P0-11、P1-1..P1-9、P2-1..P2-5 全部 25 项优化，共 9 个功能/重构里程碑提交）  
> 测试与部署环境：Windows 11 家庭版 `10.0.26200` / Intel i9-14900HX / Intel UHD + NVIDIA RTX 4060 Laptop / `rustc 1.101.0`

## 1. 核心结果总览

本次改版解决了审计报告 [architecture-optimization-audit-v52.2.md](./architecture-optimization-audit-v52.2.md) 中的全部 25 项问题，实机常驻私有内存下降 **42.5%~45.6%**、内核句柄下降 **26.2%~27.7%**、常驻线程减少 **14~16 条**，全部 17 个 GPU 表面统一至 DirectWrite，所有 `clippy` 正确性/可疑/性能告警清零，本机桌面常驻版本已安全备份并完成热更新。

## 2. 本机实机常驻进程前后对比

实机同一路径 `D:\一般下载软件\MacDock-V51.1-Windows-x64\macdock.exe`（Session 1 交互桌面、同一份用户配置 `config.json` 与同一批固定 Dock 图标）实测对比：

| 指标 | 改版前（审计采样，PID 26020） | 改版前（替换前实测，PID 26020） | 改版后（稳态实测，PID 24364） | 变化幅度 |
| :--- | ---: | ---: | ---: | :--- |
| 私有提交内存 (`PrivateMemorySize64`) | 174.70 MB | 184.68 MB（峰值 200.40 MB） | **100.52 MB** | **-74.2 ~ -84.2 MB（-42.5% ~ -45.6%）** |
| 工作集内存 (`WorkingSet64`) | 62.50 MB* | 52.67 MB* | 82.32 MB | 移除启动期自清 `K32EmptyWorkingSet`，消除人为软缺页 |
| 进程线程数 (`Threads`) | 93 | 95 | **79** | **-14 ~ -16（-15.1% ~ -16.8%）** |
| 内核句柄数 (`HandleCount`) | 1,104 | 1,127 | **815** | **-289 ~ -312（-26.2% ~ -27.7%）** |
| 磁盘图标缓存 (`icon-cache/*.mdic`) | 无 | 无 | 6 项 / 189.9 KB | 新增 32 MB 上限版本化磁盘缓存，冷启动免重复提取 |
| 进程响应状态 (`Responding`) | True | True | True | 正常服务桌面会话 |

> *说明：改版前在启动后立即对自身调用 `K32EmptyWorkingSet` 强制换出页面，造成 `WorkingSet64` 表面偏低但 `PrivateMemorySize64` 高达 174.7~200.4 MB；改版后移除了 `trim_self_working_set()` 自清，工作集真实贴近常驻内存，真实私有提交内存大幅下降近半（主要来自 P0-4 消除第二 `ID3D11Device`、P0-6 懒加载 Genie/Picker/Switcher GPU 表面及 P0-5 合并后台工作线程）。

## 3. Release `--bench` 120 帧热态性能对比

> 口径说明：改版前 `--bench` 未包含预热帧，且将每帧同步 PCIe Staging 读回时间混计入 `mean_ms`/`p95_ms`/`max_ms`（Dock 与 Genie 仅在末帧同步读回导致 `max_ms` 出现 7.5~9.5 ms 尖峰）。改版后（P1-2）统一增加 2 帧预热，并将纯 GPU 提交耗时（`mean_ms`/`p50_ms`/`p95_ms`/`max_ms`）与同步读回耗时（`readback_mean_ms`）拆分报告。

| Surface | 改版前 `mean_ms` | 改版前 `p95_ms` | 改版前 `max_ms` | 改版后 `mean_ms`（提交） | 改版后 `p95_ms`（提交） | 改版后 `max_ms`（提交） | 改版后 `readback_mean_ms` |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `Dock` | 0.102 | 0.108 | 7.509 | **0.049** | **0.089** | **0.129** | 2.026 |
| `Genie` | 0.082 | 0.013 | 9.460 | **0.004** | 0.017 | **0.087** | 1.654 |
| `MenuBar` | 0.084 | 0.102 | 0.643 | **0.002** | **0.003** | **0.009** | 0.072 |
| `ControlCenter` | 0.258 | 0.329 | 0.894 | **0.007** | **0.009** | **0.082** | 0.224 |
| `Launchpad` | 1.156 | 1.339 | 3.522 | **0.008** | **0.014** | **0.094** | 0.588 |
| `Osd` | 0.057 | 0.062 | 0.586 | **0.003** | **0.005** | **0.086** | 0.100 |
| `Alert` | 0.158 | 0.170 | 1.086 | **0.005** | **0.006** | **0.108** | 0.170 |
| `Snip` | 0.624 | 0.740 | 1.811 | **0.003** | **0.005** | **0.015** | 0.646 |

## 4. `--verify-surfaces` 离屏渲染与视觉质量对比

18 个输出面全部维持 `d3d11_dcomp` 后端并经多轮高分辨率视觉抽检（M2 4/4、M5 6/6、Release 终检 6/6 全部 PASS）：

- **Dock (`Dock.png`)**：画布由 `760×160` 增至 `760×192`，移除 `d > 28*dpi` 硬截断阴影与固定槽距造成的 0.02 px 图标重叠，`last_cpu_us` 由 `12,862 us` 降至 `88 us`，边线高光对齐 1 物理像素。
- **MenuBar (`MenuBar.png`)**：修复 `over_app` 路径 `alpha = 0xEB` 预乘越界与深灰底 ClearType 次像素彩边，新增 RGB 向灰度收敛阻尼与半透明/淡出自动回退灰度路径。
- **Osd / Alert / Snip / Picker / Switcher / Dock 文本**：全部下线旧版 GDI 2x 文本，统一至 DirectWrite 灰度覆盖率与固定槽位纹理更新；`Alert.png` 接入 `i18n` 本地化。
- **Genie (`Genie.png`)**：`last_cpu_us` 由 `859 us` 降至 `25 us`，并增加 2.5 s 空闲宽限释放 4x MSAA 缓冲。

## 5. 架构治理、静态质量与测试覆盖对比

| 维度 | 改版前 (`90f072c`) | 改版后 (`927cfb0`) | 改善详情 |
| :--- | :--- | :--- | :--- |
| `rustc` 编译告警 | 21 条 `dead_code`（`bin`） | **0 条** | 删除约 1,100 行死 CPU 玻璃代码 |
| `clippy` 正确性/可疑/性能 | 含 17 条 `missing_transmute_annotations`、4 条 `clippy::perf`、23 条 `dead_code` | **`-D correctness/suspicious/perf` 0 错误** | CI 门禁直接阻断回归；`clippy::all` 仅余 98 条风格建议（主为 `chunks_exact_to_as_chunks`） |
| 单元测试数量 | 172 passed（5 个核心模块零测） | **175 passed**（跳过 3 项本机应用探针 + 3 项 `#[ignore]`） | 新增 `main`、`taskbar`、`dropfiles`、`fly_settings`、`fly_sysmon`、ClearType、TexCache、多屏全屏、磁盘缓存等回归测试 |
| CI / Release 测试门禁 | 无 `ci.yml`；`release.yml` 仅测 12 模块前缀、跳过 `cli_acceptance` | 新增 `ci.yml`；双工作流均跑全量单测 + `cli_acceptance` | 覆盖全部模块 |
| 超大单文件治理 | `dock.rs` 4,199 行、`gfx.rs` 2,245 行、`win_takeover.rs` 1,261 行 | `src/dock/` 8 文件、`src/gfx/` 5 文件、`src/win_takeover/` 4 文件 + `src/gpu_core/` + `src/samples.rs` + `src/win_util.rs` | `dock/mod.rs` 1,386 行、`gfx` 最大 536 行、`win_takeover` 最大 659 行 |
| `flyout.rs` 生产环依赖 | 9 对双向循环依赖 | **0 对生产环依赖** | 迁出 `samples.rs`、迁入 `MenuWatch`、`fly_settings` 改返回 `Cmd::Emit` |
| `Cargo.toml` 特性 | 含 6 个冗余 `windows` 特性 | **移除 6 个未用特性** | 精简编译依赖面 |
| Release 二进制体积 | 2,690,048 B (~2.57 MB) | 2,797,568 B (~2.67 MB) | +105 KB（新增磁盘缓存、Waitable 链、RAII FFI 与多屏全屏逻辑） |

## 6. 本机更新与回滚记录

- **更新时间**：2026-12-25 15:46–15:48（CST）
- **部署目标**：`D:\一般下载软件\MacDock-V51.1-Windows-x64\macdock.exe`
- **构建来源**：`d:\.gemini\MacDock\target\release\macdock.exe`（分支 `codex/v49.2`，提交 `927cfb0`）
- **旧版备份**：`D:\一般下载软件\MacDock-V51.1-Windows-x64\macdock.exe.v52.2.bak`
  - 大小：`2,690,048` 字节
  - SHA-256：`61B54D0E4F90AFD4C27F591FCFB51495FA5FAE8F88DFB819C189BD7F938F775A`
- **新版校验**：`D:\一般下载软件\MacDock-V51.1-Windows-x64\macdock.exe`
  - 大小：`2,797,568` 字节
  - SHA-256：`9C43BC2BA3E9398DB6371B9336EB7712A790255955A73C38B5821BA500588409`
- **字体资源校验**：`D:\一般下载软件\MacDock-V51.1-Windows-x64\fonts\` 中 6 个文件与仓库 `fonts/` 字节长度完全一致，无需改动。
- **拉起验证**：通过 `Win32_Process.Create` 在交互桌面 Session 1 拉起，稳态 PID `24364`，`Responding = True`，私有提交内存 `100.52 MB`，线程 `79`，句柄 `815`，磁盘缓存 `icon-cache/` 已生成 6 项。
- **回滚方式**：如需回退至改版前版本，结束 `macdock.exe` 后将 `macdock.exe.v52.2.bak` 重命名覆盖回 `macdock.exe` 即可。

## 7. 里程碑提交清单（`90f072c..927cfb0`）

1. `fc41daa` — `docs: add v52.2 architecture and optimization audit report`
2. `cba3539` — `chore(p0-11): add full CI workflow, fix transmute/test-module lints, remove dead CPU glass paths`
3. `7ef7162` — `fix(p0-1,p0-2,p0-3): ClearType premul/chroma damping, TexCache frame pinning, Dock shadow & spacing`
4. `74f2828` — `fix(p0-4,p0-8,p0-9,p0-10): single D3D11 device, GPU/WARP recovery, persisted restore state, multi-monitor Flyout DPI`
5. `e4a0836` — `perf(p0-5,p0-6,p0-7): shared cold-start capture, async tiles, lazy GPU surfaces, event-driven SMTC/net & persistent workers`
6. `2141b9d` — `perf(gpu): unify DirectWrite text, O(1) LRU, fixed slots, and split bench timing (P1-1..P1-4)`
7. `e3f16db` — `fix(runtime): async SysMon/WMI cache, hook & message safety, per-monitor fullscreen (P1-5..P1-7)`
8. `3ae033d` — `refactor(arch): extract gpu_core/samples, decouple flyout cycles, split large modules, trim Cargo features (P1-8..P1-9)`
9. `fd6d970` — `perf(polish): waitable swapchains, disk icon cache, mtime guards, partial cache trim, modal/DPI polish (P2-1..P2-4)`
10. `927cfb0` — `chore(quality): RAII FFI wrappers, shared win_util, graceful shutdown, full unit tests, clippy perf gate (P2-5)`
