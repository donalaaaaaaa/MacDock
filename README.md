**English** | [简体中文](README.zh-CN.md)

# MacDock · GPU-Accelerated macOS Dock for Windows 11

![Windows 11](https://img.shields.io/badge/Windows-11%20x64-0078D4?logo=windows11&logoColor=white)
![Rust](https://img.shields.io/badge/Rust-Native-CE422B?logo=rust&logoColor=white)
![Direct3D 11](https://img.shields.io/badge/Renderer-Direct3D%2011%20%2B%20DirectComposition-6E4FB8)
[![License: MIT](https://img.shields.io/badge/License-MIT-34C759)](LICENSE)

A lightweight, ultra-fast macOS-style Dock, Menu Bar, GPU Genie, Spotlight, Apps drawer, Control Center, and Alt+Tab Switcher for Windows 11 — written in native Rust.

<p align="center"><img src="docs/cover.png" alt="MacDock for Windows 11" width="600"></p>

## What's New in V51.4

- **Airy Adaptive Dock Wing Spacing & Zero-Jitter Static Anchors (`dock_wings.rs`)**:
  - Anchors the left Music capsule and right Quick-Action capsule to the resting Dock edges with a generous adaptive gap (`~44–56 DIP` at rest, `~21–34 DIP` at peak magnification) and concentric button layout, keeping both wings rock-steady (`0 px` shift) during Dock magnification while preserving 100% click-through gaps.
- **Pure-Rust Apple Clear Liquid Glass Alert Modal (`alert.rs`) — Zero Win32 `MessageBoxW`**:
  - Replaces all 8 legacy Win32 `MessageBoxW` dialogs (Lock Screen, Quit Dock, Close Window / Quit App, Restart / Shut Down, Sleep error, Menu exit guard) and Windows Recycle Bin confirmation UI with a non-blocking, adaptive light/dark Clear Liquid Glass alert sheet that frees 100% of its graphics memory on close.
- **Pure-Rust Zero-Idle-RAM Native Screenshot (`snip.rs`) + `Win+Shift+S` / `ScreenClippingHost.exe` Takeover**:
  - Replaces heavy WinUI3 `ms-screenclip:` with an instant 144 Hz dirty-rect `BitBlt` capture overlay, synchronous 24bpp `CF_DIB` clipboard copy, background WIC lossless PNG save to `Pictures\Screenshots`, symmetric Clear Liquid Glass toast (`osd::show_toast`), and automatic `ScreenClippingHost.exe` memory reclamation.
- **Top-Right Apple macOS 26 Tahoe Clear Liquid Glass + Adaptive Ink (V51.3)**:
  - Upgrades Control Center, Notification Center, and the Tray popup from dark frosted acrylic boxes to optical Clear Liquid Glass (`blur_clamped` + `clear_glass` + thin directional Fresnel rims). Control Center and Notification Center render as floating glass cards with transparent gaps, adaptive dark/light ink over bright white windows vs. wallpapers, crisp light-mode slider contrast, and automatic monochrome template tray icon inversion.
- **Persistent One-Click Clear All & Per-Item Notification Dismiss**:
  - Replaces memory-only collapse with persistent **Clear All**, hover `×` dismiss buttons on cards & stacks, best-effort Windows `UserNotificationListener` clearing, and immediate Dock unread badge sync (`Ev::BadgesChanged`).
- **Restored Bottom Dock Clear Liquid Glass Wing Capsules (`dock_wings.rs`)**:
  - Brings back the Left Music playback capsule (Prev / Play-Pause / Next, expanding into a Now Playing card with album art and media-key fallback) and Right Quick Actions capsule (Show Desktop / Screenshot / Lock Screen confirmation) using the same D3D11 Clear Liquid Glass shader and exact `SetWindowRgn` multi-rect click-through, plus moves Control Center media polling back to an MTA background worker and adds Lock Screen to Control Center.
- **Apple-style Clear Liquid Glass Dock + frameless transparent icons (V51.1–V51.2)**:
  - Replaces milky frosted acrylic pre-blur and misaligned 720×240 wallpaper downscaling with a crisp 1:1 native-pixel edge strip + unblurred live window capture, shaded in HLSL with a crystal-clear center, monotonic edge-bevel optical refraction, subtle RGB chromatic dispersion, directional Fresnel rim highlights, dual-contrast separators, and soft grounded shadows.
  - **Menu Bar deduplication**: removes the duplicate two-switch Control Center icon and keeps the Wi-Fi icon as the single Control Center trigger (with highlight and `Win+A` anchoring).
  - **Cross-process click-through fix**: splits the Direct3D 11 + DirectComposition visual surface onto a dedicated `WS_EX_LAYERED | WS_EX_TRANSPARENT` window while keeping the input window tightly fitted to the visible Dock plate, and guards `WH_KEYBOARD_LL` against stale Win modifier state.
  - **Crisp system tray icons & full Simplified Chinese UI**: native-resolution `HICON` extraction at `SM_CXSMICON` and complete Simplified Chinese localization.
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
- Local settings: `%APPDATA%\MacDock-Preview-V2\config.json` ([Quick Start](docs/quick-start.en.txt) · [Release Notes](docs/release-v51.4.md)).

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
