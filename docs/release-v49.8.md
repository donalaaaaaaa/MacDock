# MacDock V49.8 · Windows 11 x64 · Portable / 便携版

[Download ZIP / 下载便携版](https://github.com/donalaaaaaaa/MacDock/releases/download/v49.8/MacDock-V49.8-Windows-x64.zip) · [SHA-256](https://github.com/donalaaaaaaa/MacDock/releases/download/v49.8/SHA256SUMS.txt)

## 简体中文

### 本次二开更新内容

1. **自适应默认固定应用（默认上限 10）与失效空位修复**
   - 移除 `Config::default()` 中硬编码的第三方应用（如未安装的 Outlook、Discord 等），新增可配置上限 `MaxAutoPinned`（默认 `10`，范围 `2..=20`）。
   - 首次启动自动读取 Windows 任务栏固定快捷方式，并结合本机 `shell:AppsFolder` 实际已安装应用按优先级自适应填充（严格不超过上限）。
   - 运行时自动隐藏旧配置中本机未安装的失效固定项，彻底消除 Dock 中间透明空洞；已安装但图标解码失败的应用自动生成圆角首字母兜底图标。
2. **渲染与缓存性能优化**
   - 缓存底板 6 层外阴影图层（`shadow_layer`），消除每帧 6 次 `EvenOdd` 矢量路径重建。
   - 按图标指针缓存底部反射主色（`Item::reflection`），消除每帧逐图标像素重采样。
   - 复用 `frame_key_buf` 缓冲区并用无分配 FNV-1a `sig_hash` 替代每次刷新拼接字符串。
   - 优化 `gfx::finish_dock` 与 `dock_controls::transmit` 扫描线内循环，预计算水平方向查找表。
3. **动画过渡弹簧化优化**
   - 自动隐藏/唤出升级为解析临界阻尼弹簧（`glide` + `hide_velocity`），起止连续且中途折返保留速度。
   - 左侧音乐胶囊横向伸缩升级为解析弹簧过渡（`expand_t`），切换歌曲卡片时右边缘严格锚定不抖动。
   - 悬停标签新增平滑弹簧滑动与柔和浮现位移；悬停波稳态退出保留瞬时缩放速度，退场移除阈值收紧至 `0.008`。

---

## English

### Highlights

1. **Adaptive Default Pinned Apps (Cap 10) & Missing-Slot Fix**
   - Removed hardcoded third-party defaults (Outlook, Discord, etc.) from `Config::default()`, replacing them with adaptive first-run discovery from Windows Taskbar pins and installed `shell:AppsFolder` apps capped by `MaxAutoPinned` (default `10`, range `2..=20`).
   - Automatically hides uninstalled pinned entries at runtime to eliminate blank dock gaps, and synthesizes a rounded monogram fallback icon when an installed app lacks a decodable icon.
2. **Rendering & Cache Optimizations**
   - Cached the 6-layer outer drop shadow (`shadow_layer`), per-icon reflection RGB (`Item::reflection`), reusable `frame_key_buf`, and allocation-free FNV-1a `sig_hash`.
   - Precomputed horizontal scanline lookup tables in `gfx::finish_dock` and `dock_controls::transmit`.
3. **Smoother Spring Transitions**
   - Upgraded dock auto-hide/reveal, left music capsule horizontal expand/collapse (`expand_t`), and hover tooltip glide to analytic critically damped springs, with velocity handoff on hover-wave exits.
