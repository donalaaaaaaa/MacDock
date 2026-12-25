# MacDock V51.2 · Apple Clear Liquid Glass Dock & Deduplicated Menu Bar

## 简体中文

1. **升级为 Apple 风格清透光学液态玻璃（Clear Liquid Glass）程序坞**
   - 修复旧版 `wallpaper_band` 将整屏壁纸压缩到 720×240 并居中裁剪导致底部壁纸错位发糊的问题，改为直接按 1:1 原生分辨率精准提取程序坞边缘条带（仅增加约 1 MB 常驻内存），并移除 CPU 端强制三遍盒式模糊。
   - 重写 `dock.hlsl` 为光学清透液态玻璃：中心区零白雾、零二次模糊 1:1 透传壁纸与实时窗口，圆弧倒角处做真实无折叠透镜折射、边缘 RGB 色散、方向性菲涅耳玻璃边缘高光与轻盈内折射槽，配合双对比度分割线与柔和接地投影。
2. **精简顶部菜单栏重复入口**
   - 移除右侧与 Wi-Fi 功能完全重复的控制中心双开关图标（`Item::Cc`），仅保留 Wi-Fi 键作为控制中心入口，点击与 `Win+A` 均准确锚定并高亮 Wi-Fi 图标。

## English

1. **Upgraded Dock to Apple-style Clear Liquid Glass**
   - Replaced the misaligned 720×240 downscaled wallpaper crop and CPU multi-pass acrylic blur with an exact 1:1 native-resolution Dock edge strip (`wallpaper_band` / `render_desktop_strip`), eliminating milky acrylic wash and background offset.
   - Rebuilt `dock.hlsl` around crystal-clear optical transmission in the center, fold-free perimeter bevel refraction, subtle chromatic dispersion, directional Fresnel rim lighting, dual-contrast separators, and soft ambient shadows.
2. **Deduplicated Menu Bar controls**
   - Removed the redundant Control Center two-switch icon (`Item::Cc`) and kept the Wi-Fi icon (`Item::Net`) as the sole Control Center trigger, highlight, and `Win+A` anchor.
