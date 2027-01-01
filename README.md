# MacDock beta1.0 — Windows 11 Crystal Liquid Glass Desktop Suite

纯 Rust + Win32 + Direct3D 11 + DirectComposition + HLSL 原生重写的 Windows 11 液态透明玻璃桌面套件（无 WebView / Electron 依赖），覆盖 **底部 Dock、右下角原位状态胶囊、三大系统浮层、原生文件资源管理器（含原生回收站）、原生任务管理器（含 RAMMap 内核清理）以及安全可回滚的 L1/L2 系统接管闭环**。

## 套件架构（8 个 Workspace 成员）

| 模块 | 路径 | 职责 |
|---|---|---|
| **MacDock 主栏与浮层** | `src/` (`winbar-a`) | 居中液态玻璃 Dock（含右侧实时空/满废纸篓）、右下角状态胶囊、`Win+X` / `Win+A` / `Win+N` 浮层、隐藏托盘代理及系统接管总控。 |
| **MacExplorer** | `apps/macexplorer/` | 独立按需液态玻璃文件资源管理器：多标签、面包屑、**纯 Rust 原生回收站**、ZIP 预览/解压/压缩、内外拖放移动/复制、缩略图网格视图、CF_HDROP 剪贴板与浮层右键菜单。 |
| **MacTaskMgr** | `apps/mactaskmgr/` | 独立按需液态玻璃任务管理器：进程 / 性能 / 启动项 / 服务 / 详细信息 5 页签、3 级分组、RAMMap 级内核内存清理、进程优先级与暂停/恢复控制、防 IFEO 递归逃生。 |
| **IFEO 防呆垫片** | `apps/macdock-ifeo-shim/` | `no_std` 极小垫片（~10 KB）：拦截 `taskmgr.exe`，按住 `Shift` 或安全模式直通原生，300ms 崩溃自动回退，内置防递归调试启动。 |
| **共享玻璃渲染引擎** | `crates/macdock-glass/` | D3D11 + DirectComposition + HLSL 窗后实时光学折射、DirectWrite ClearType、虚拟滚动与矢量图标。 |
| **IPC 与事务回滚层** | `crates/macdock-ipc/` | 带 DACL/SQOS 的单实例命名管道、HKLM IFEO 与 HKCU Explorer/回收站 L2 事务管理器、`RestoreManifest` 白名单原子回滚、崩溃循环看门狗。 |
| **系统遥测与内核层** | `crates/macdock-telemetry/` | 进程/性能/D3DKMT GPU/零提权网络/启动项/服务采集、进程优先级/暂停/树终止与原生 RAMMap 内核清理。 |
| **原生安装/卸载器** | `installer/` | 单文件零依赖 Windows 安装向导，完整内嵌全部 4 个运行时二进制、Nilesoft 预设与离线恢复脚本，注册标准「应用和功能」卸载。 |

## 核心特性

- **双胶囊底部布局 + 原生废纸篓**：
  - **居中液态玻璃 Dock**：`52dp` 高、`20dp` 圆角、自动预留底部 `68dp` AppBar 工作区（Explorer 重启自愈）、全屏自动让位、自动防无边框最大化窗口遮挡（Electron/Codex）、多应用平滑缩容、拖拽排序、拖入 `.exe/.lnk` 固定、多窗口分组与悬停列表。
  - **最右侧的废纸篓图标**与应用区之间没有分割线。图标实时显示空满状态，悬停时显示项数与体积。左键打开 `MacExplorer` 回收站，旧版组件缺少兼容标记时回退到系统回收站。拖入本地文件或文件夹时保留永久删除警告。应用过多时可通过废纸篓左侧的 **…** 或鼠标滚轮翻页。
  - **右下角原位状态胶囊**：`^` 隐藏托盘代理 | `中`/`英` 真实输入法状态与切换 | `Wi-Fi · 音量 · 充电电池` | 两行右对齐时钟日期。
- **三大真折射玻璃浮层**：
  - **`Win+X` / 右键开始按钮**：双列紧凑系统工具与电源菜单（锁定/睡眠/3 秒二次确认重启关机）。单按 `Win` 与左键开始按钮保持 100% Windows 11 原生开始菜单。
  - **`Win+A` / 快捷控制**：Wi-Fi/蓝牙（含外设实时电量）/节能/深浅外观开关、内置屏亮度与 Core Audio 音量滑块。
  - **`Win+N` / 通知中心 + 中国农历 + 专注会话**：通过系统内置 `winsqlite3.dll` 读取真实 `wpndatabase.db` 通知，内置 1900–2100 中国农历月历与勿扰联动专注倒计时。
- **L1 + L2 系统接管与零残留回滚**：
  - **L1 快捷键路由**：`Ctrl+Shift+Esc` → `MacTaskMgr`；`Win+E` / Dock 图标 → `MacExplorer`。
  - **L2 深度接管总控**（Dock / 状态胶囊右键 → **系统接管** 子菜单或 CLI）：
    - **任务管理器 IFEO**：坚守 `C:\Program Files\MacDock\` ACL 安全红线，开启时 UAC 提权原子同步 `macdock-ifeo-shim.exe` + `MacTaskMgr.exe` 并写双视图 HKLM IFEO。
    - **文件夹/盘符/桌面回收站 L2**：零提权写 `HKCU` `Directory`、`Drive` 与回收站 `CLSID\{645FF040-5081-101B-9F08-00AA002F954E}`（含 `DelegateExecute=""` 覆写），全部纳入 `RestoreManifest` 原子回滚。
    - **Nilesoft Shell 右键暗玻璃预设**：内置 `nilesoft/` 预设（含加固 7-Zip 菜单），支持右键「同步 Nilesoft 右键暗玻璃预设」或 `--sync-nilesoft` 一键备份并同步。
- **安全与紧急兜底**：
  - 普通退出保留 L2 独立生效（不弹 UAC）；紧急快捷键 **`Ctrl + Alt + Shift + Q`** 或 **`MacDock.exe --restore`** 立即恢复原生任务栏并全量回滚 L2 注册表（含离线 `.reg` 兜底文件）。
- **资源占用参考**：稳态独占内存约 **16–29 MB**、GPU 显存约 **25 MB**、空载 CPU **< 0.1%**，详见 [docs/资源占用记录.md](docs/资源占用记录.md)。

## 构建、热更新与交付

```powershell
# 先构建四个运行程序，使用真实载荷运行全工作区测试，再打包到 dist/
.\scripts\build-release.ps1

# 独立解耦热更新单个组件（不干扰其他运行中应用，不覆盖便携版 data/）
.\scripts\hot-update.ps1 -Target dock
.\scripts\hot-update.ps1 -Target explorer
.\scripts\hot-update.ps1 -Target taskmgr     # IFEO 开启时自动提权同步 Program Files 副本，可加 -SkipIfeoSync 跳过
.\scripts\hot-update.ps1 -Target all

# 全新检出也可直接运行，安装器单测默认使用测试载荷
cargo test --workspace --locked
```

热更新会请求目标目录中的组件正常退出。若组件仍在运行，请先完成手头的文件操作，关闭对应窗口后重试。手工构建安装器时，先执行 `cargo build --release --locked -p winbar-a -p macexplorer -p mactaskmgr -p macdock-ifeo-shim`，再执行 `cargo build --release --locked -p macdock-setup`。

### 常用 CLI 参数（`MacDock.exe`）

```powershell
MacDock.exe --takeover-status      # 查看 IFEO / Explorer L2 / Nilesoft 当前接管状态
MacDock.exe --enable-explorer-l2   # 开启文件夹/盘符/桌面回收站 L2（零提权）
MacDock.exe --disable-explorer-l2  # 关闭并原子回滚 Explorer L2
MacDock.exe --enable-ifeo          # UAC 提权部署到 C:\Program Files\MacDock 并开启任务管理器 IFEO
MacDock.exe --disable-ifeo         # 关闭并清理双视图任务管理器 IFEO
MacDock.exe --sync-nilesoft        # 备份并同步暗玻璃右键预设到已安装的 Nilesoft Shell
MacDock.exe --restore              # 全量恢复原生任务栏并回滚所有 L2 接管
MacDock.exe --smoke-test           # 无侵入冒烟自检
```

### 交付物（`dist/`）

- **`MacDock-v1.0.0-beta.1-portable.zip`（便携免安装版）**：含全部 4 个二进制、`portable.flag`、离线恢复脚本与 `nilesoft/` 预设，数据写入同目录 `data\`。
- **`MacDock-Setup-v1.0.0-beta.1.exe`（原生安装/卸载包）**：单文件零依赖向导，完整内嵌 `MacDock.exe`、`MacTaskMgr.exe`、`MacExplorer.exe`、`macdock-ifeo-shim.exe` 与 `nilesoft/` 预设，默认安装至 `%LOCALAPPDATA%\Programs\MacDock`，支持「应用和功能」一键卸载与 L2 自动回滚。
- **`dist/MacExplorer/` & `dist/MacTaskMgr/`**：独立解耦伴生目录，支持按应用零干扰热更新与非便携 Explorer L2 指向。

## 许可证

详见 [LICENSE](LICENSE)。
