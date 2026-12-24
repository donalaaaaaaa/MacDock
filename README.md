**English** | [简体中文](README.zh-CN.md)

# MacDock · GPU-Accelerated macOS Dock for Windows 11

![Windows 11](https://img.shields.io/badge/Windows-11%20x64-0078D4?logo=windows11&logoColor=white)
![Rust](https://img.shields.io/badge/Rust-Native-CE422B?logo=rust&logoColor=white)
![Direct3D 11](https://img.shields.io/badge/Renderer-Direct3D%2011%20%2B%20DirectComposition-6E4FB8)
[![License: MIT](https://img.shields.io/badge/License-MIT-34C759)](LICENSE)

A lightweight, ultra-fast macOS-style Dock, Menu Bar, GPU Genie, Spotlight, Apps drawer, Control Center, and Alt+Tab Switcher for Windows 11 — written in native Rust.

<p align="center"><img src="docs/cover.png" alt="MacDock for Windows 11" width="600"></p>

## What's New in V51.0

- **Fully transparent frameless Dock (on by default)**:
  - `DockTransparent: true` skips the D3D11 liquid-glass plate pass and never starts `Windows.Graphics.Capture` wallpaper capture / blur caches, cutting RAM and VRAM. Icons sit on a soft grounded drop shadow with dark contrast halos on running-app dots.
  - `IconTiles: false` removes rounded icon plates. The Apps glyph is a frameless 3×3 color-dot grid; UWP / Store matching prefers unplated `altform-unplated` logos over boxed `scale-*` tiles.
- **Native Rust takeover of heavy Windows shell hosts** (`win_takeover.rs` / `clipboard.rs` / `osd.rs` / `fly_sysmon.rs`):
  - Low-latency `WH_KEYBOARD_LL` maps Win tap → Apps drawer, `Win+S` / `Win+Q` → Spotlight, `Win+A` → Control Center, `Win+N` → Notification Center, `Win+V` → native clipboard history. System chords such as `Win+E/D/L/arrows/Shift+S/Tab` stay with Windows.
  - Recycles redundant XAML / WebView2 hosts (`StartMenuExperienceHost`, `SearchHost`, `Widgets`, `ShellExperienceHost`) without touching `explorer.exe`, trims working sets, and restores every per-user HKCU policy on quit or `--restore`.
  - Idle clipboard listener (< 100 KB), volume HUD that frees its DIB after fade-out, and an on-demand activity / memory monitor.

## Architecture Highlights (V50.0 base)

- **100% GPU Liquid Glass Dock (`dock_gpu.rs` + `dock.hlsl`)**: Zero `UpdateLayeredWindow` blits and zero per-frame CPU pixel loops. Renders analytical SDF rounded plates, soft drop shadows, chromatic bevel refraction, real-time cursor moving lens, and hardware-mipmapped icons via Direct3D 11 + DirectComposition (`< 0.1 ms` CPU/frame, locked 120–360 Hz, 0% CPU when idle).
- **Analytical Spring Physics (`anim.rs`)**: Exact closed-form damped harmonic oscillators (refresh-rate invariant at 60–360 Hz) with velocity-preserving interruption across magnification, auto-hide, tactile press squash/rebound, drag pendulum tilt, ballistic launch bounce, and morphing hover tooltips.
- **Pure-GPU Genie (`genie.rs` + `genie_gpu.rs`)**: 4× MSAA Direct3D 11 + DirectComposition Bezier funnel with mid-flight reversal and zero disk snapshot caching.
- **Focused & Lean**: Adaptive first-run pinned apps (cap 10), missing-slot auto-hide, multi-monitor secondary docks, Downloads stack, drag-and-drop onto apps/Recycle Bin, WeChat tray recall, live DWM window previews, Spotlight (`Alt+Space`), and macOS `Alt+Tab` / `Alt+\``.

## Usage & Taskbar Recovery

- Extract the portable ZIP (keep the `fonts` folder) and run **`macdock.exe`**. Use **`IconTool.exe`** to override or resize individual Dock icons.
- Quit via top-left menu → **Quit Dock** (or right-click a gap on the Dock) to restore the Windows taskbar.
- Emergency taskbar restore: `.\macdock.exe --restore`
- Local settings: `%APPDATA%\MacDock-Preview-V2\config.json` ([Quick Start](docs/quick-start.en.txt) · [Release Notes](docs/release-v51.0.md)).

## Build from Source (Windows 11 x64)

```powershell
rustup toolchain install stable-x86_64-pc-windows-gnu
cargo +stable-x86_64-pc-windows-gnu test --locked --target x86_64-pc-windows-gnu
cargo +stable-x86_64-pc-windows-gnu build --release --locked --target x86_64-pc-windows-gnu
Copy-Item -LiteralPath .\fonts -Destination .\target\x86_64-pc-windows-gnu\release -Recurse -Force
.\target\x86_64-pc-windows-gnu\release\macdock.exe
```

## Credits & License

MIT License ([LICENSE](LICENSE)). Based on [GodrezJr2/MacDock](https://github.com/GodrezJr2/MacDock) and [Yuniuy/MacDock](https://github.com/Yuniuy/MacDock). Fonts ([Inter](fonts/Inter-OFL.txt), [Source Han Sans](fonts/SourceHanSans-OFL.txt)) under SIL OFL.
