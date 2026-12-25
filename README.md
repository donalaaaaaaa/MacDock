**English** | [简体中文](README.zh-CN.md)

# MacDock · GPU-Accelerated macOS Dock for Windows 11

![Windows 11](https://img.shields.io/badge/Windows-11%20x64-0078D4?logo=windows11&logoColor=white)
![Rust](https://img.shields.io/badge/Rust-Native-CE422B?logo=rust&logoColor=white)
![Direct3D 11](https://img.shields.io/badge/Renderer-Direct3D%2011%20%2B%20DirectComposition-6E4FB8)
[![License: MIT](https://img.shields.io/badge/License-MIT-34C759)](LICENSE)

A lightweight, ultra-fast macOS-style Dock, Menu Bar, GPU Genie, Spotlight, Apps drawer, Control Center, and Alt+Tab Switcher for Windows 11 — written in native Rust.

<p align="center"><img src="docs/cover.png" alt="MacDock for Windows 11" width="600"></p>

## What's New in V51.1

- **Translucent Liquid Glass Dock + frameless transparent app icons (default)**:
  - Restores the translucent Liquid Glass Dock bar (`DockTransparent: false`) by default while keeping app icons frameless (`IconTiles: false`, like the Recycle Bin) with no opaque square/squircle backing plates; upgrades pre-v51.1 configs once automatically while respecting subsequent toggles in Settings.
  - **Cross-process click-through fix**: splits the Direct3D 11 + DirectComposition visual surface onto a dedicated `WS_EX_LAYERED | WS_EX_TRANSPARENT` window while keeping the input window tightly fitted to the visible Dock plate, so transparent headroom above/beside the Dock never blocks clicks or typing in underlying apps. Also guards `WH_KEYBOARD_LL` against stale Win modifier state after Lock Screen / UAC.
  - **Crisp system tray icons & full Simplified Chinese UI**: extracts tray `HICON`s at native bitmap dimensions and renders them pixel-aligned at `SM_CXSMICON` (eliminating GDI stretch + double-resample blur), and completes Simplified Chinese localization for the Menu Bar, Apple menu, Settings, Clipboard, and Activity Monitor.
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
- Local settings: `%APPDATA%\MacDock-Preview-V2\config.json` ([Quick Start](docs/quick-start.en.txt) · [Release Notes](docs/release-v51.1.md)).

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
