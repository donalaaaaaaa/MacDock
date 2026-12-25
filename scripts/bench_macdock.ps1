<#
.SYNOPSIS
    Reproducible Windows 11 before/after benchmark for MacDock (baseline commit fa2cb7e vs upgraded build).
.DESCRIPTION
    1. Builds (or reuses) an isolated git worktree at baseline commit `fa2cb7e` in $env:TEMP.
    2. Runs identical Idle (10s) and Active Shared Workloads (Dock hover sweep, Control Center + Bluetooth,
       Launchpad open + "code" search + wheel scroll, Snip overlay open + drag + Esc) against both builds
       using isolated temporary APPDATA directories and guaranteed `--restore` cleanup.
    3. Measures the upgraded Control Center inline Wi-Fi sub-panel leg and `--bench` GPU micro-benchmark.
    4. Writes structured JSON and a Markdown comparison table to -OutDir.
#>
[CmdletBinding()]
param(
    [string]$RepoRoot = (Split-Path -Parent $PSScriptRoot),
    [string]$BaselineCommit = 'fa2cb7e',
    [string]$OutDir = '',
    [int]$IdleSeconds = 10,
    [int]$WarmupSeconds = 3,
    [switch]$SkipBaselineBuild,
    [switch]$SkipUpgradedBuild,
    [switch]$KeepBaselineWorktree
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

if ([string]::IsNullOrWhiteSpace($OutDir)) {
    $OutDir = Join-Path $env:TEMP ("macdock_bench_" + (Get-Date -Format 'yyyyMMdd_HHmmss'))
}

$existing = Get-Process -Name 'macdock' -ErrorAction SilentlyContinue
if ($existing) {
    $pids = ($existing | Select-Object -ExpandProperty Id) -join ', '
    throw "Existing macdock.exe process(es) detected (PID: $pids). Please close MacDock before running the benchmark."
}

New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$OutDir = (Resolve-Path $OutDir).Path

$NativeSource = @'
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;

namespace MacDockBench {
    [StructLayout(LayoutKind.Sequential)]
    public struct RECT {
        public int Left;
        public int Top;
        public int Right;
        public int Bottom;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct UNSIGNED_RATIO {
        public uint Numerator;
        public uint Denominator;
    }

    [StructLayout(LayoutKind.Sequential, Pack = 1)]
    public struct DWM_TIMING_INFO {
        public uint cbSize;
        public UNSIGNED_RATIO rateRefresh;
        public ulong qpcRefreshPeriod;
        public UNSIGNED_RATIO rateCompose;
        public ulong qpcVBlank;
        public ulong cRefresh;
        public uint cDXRefresh;
        public ulong qpcCompose;
        public ulong cFrame;
        public uint cDXPresent;
        public ulong cRefreshFrame;
        public ulong cFrameSubmitted;
        public uint cDXPresentSubmitted;
        public ulong cFrameConfirmed;
        public uint cDXPresentConfirmed;
        public ulong cRefreshConfirmed;
        public uint cDXRefreshConfirmed;
        public ulong cFramesLate;
        public uint cFramesOutstanding;
        public ulong cFrameDisplayed;
        public ulong qpcFrameDisplayed;
        public ulong cRefreshFrameDisplayed;
        public ulong cFrameComplete;
        public ulong qpcFrameComplete;
        public ulong cFramePending;
        public ulong qpcFramePending;
        public ulong cFramesDisplayed;
        public ulong cFramesComplete;
        public ulong cFramesPending;
        public ulong cFramesAvailable;
        public ulong cFramesDropped;
        public ulong cFramesMissed;
        public ulong cRefreshNextDisplayed;
        public ulong cRefreshNextPresented;
        public ulong cRefreshesDisplayed;
        public ulong cRefreshesPresented;
        public ulong cRefreshStarted;
        public ulong cPixelsReceived;
        public ulong cPixelsDrawn;
        public ulong cBuffersEmpty;
    }

    public sealed class WindowSnapshot {
        public IntPtr Hwnd;
        public RECT Rect;
        public double DpiScale;
    }

    public sealed class SampleSummary {
        public int Samples;
        public double DurationSec;
        public double AvgCpuPct;
        public double PeakCpuPct;
        public double AvgWorkingSetMb;
        public double PeakWorkingSetMb;
        public double AvgPrivateMb;
        public double PeakPrivateMb;
        public uint StartGdi;
        public uint EndGdi;
        public uint PeakGdi;
        public int GdiDelta;
        public uint StartUser;
        public uint EndUser;
        public uint PeakUser;
        public double AvgThreads;
        public int PeakThreads;
    }

    public sealed class ProcessSampler : IDisposable {
        private readonly Process _proc;
        private readonly int _intervalMs;
        private readonly List<double> _cpu = new List<double>();
        private readonly List<double> _wsMb = new List<double>();
        private readonly List<double> _privMb = new List<double>();
        private readonly List<uint> _gdi = new List<uint>();
        private readonly List<uint> _user = new List<uint>();
        private readonly List<int> _threads = new List<int>();
        private volatile bool _stop;
        private Thread _thread;
        private Stopwatch _sw;

        public ProcessSampler(int pid, int intervalMs) {
            _proc = Process.GetProcessById(pid);
            _intervalMs = Math.Max(50, intervalMs);
        }

        public void Start() {
            _sw = Stopwatch.StartNew();
            _thread = new Thread(Run) { IsBackground = true };
            _thread.Start();
        }

        private void Run() {
            int cpus = Math.Max(1, Environment.ProcessorCount);
            _proc.Refresh();
            TimeSpan prevCpu = _proc.TotalProcessorTime;
            long prevTicks = _sw.ElapsedTicks;
            double freq = Stopwatch.Frequency;

            CaptureInstant(-1.0);

            while (!_stop) {
                Thread.Sleep(_intervalMs);
                if (_stop) break;
                try {
                    _proc.Refresh();
                    if (_proc.HasExited) break;
                    long nowTicks = _sw.ElapsedTicks;
                    double dt = (nowTicks - prevTicks) / freq;
                    TimeSpan curCpu = _proc.TotalProcessorTime;
                    double cpuPct = dt > 0.001
                        ? ((curCpu - prevCpu).TotalSeconds / (dt * cpus)) * 100.0
                        : 0.0;
                    prevCpu = curCpu;
                    prevTicks = nowTicks;
                    CaptureInstant(Math.Max(0.0, cpuPct));
                } catch {
                    break;
                }
            }
        }

        private void CaptureInstant(double cpuPct) {
            if (cpuPct >= 0.0) _cpu.Add(cpuPct);
            _wsMb.Add(_proc.WorkingSet64 / (1024.0 * 1024.0));
            _privMb.Add(_proc.PrivateMemorySize64 / (1024.0 * 1024.0));
            _gdi.Add(Native.GetGuiResources(_proc.Handle, 0));
            _user.Add(Native.GetGuiResources(_proc.Handle, 1));
            _threads.Add(_proc.Threads.Count);
        }

        public SampleSummary StopAndSummarize() {
            _stop = true;
            if (_thread != null && _thread.IsAlive) {
                _thread.Join(2000);
            }
            _sw.Stop();
            var s = new SampleSummary();
            s.Samples = _wsMb.Count;
            s.DurationSec = Math.Round(_sw.Elapsed.TotalSeconds, 3);
            if (_cpu.Count > 0) {
                double sum = 0, peak = 0;
                foreach (var v in _cpu) { sum += v; if (v > peak) peak = v; }
                s.AvgCpuPct = Math.Round(sum / _cpu.Count, 3);
                s.PeakCpuPct = Math.Round(peak, 3);
            }
            if (_wsMb.Count > 0) {
                double sum = 0, peak = 0;
                foreach (var v in _wsMb) { sum += v; if (v > peak) peak = v; }
                s.AvgWorkingSetMb = Math.Round(sum / _wsMb.Count, 2);
                s.PeakWorkingSetMb = Math.Round(peak, 2);
            }
            if (_privMb.Count > 0) {
                double sum = 0, peak = 0;
                foreach (var v in _privMb) { sum += v; if (v > peak) peak = v; }
                s.AvgPrivateMb = Math.Round(sum / _privMb.Count, 2);
                s.PeakPrivateMb = Math.Round(peak, 2);
            }
            if (_gdi.Count > 0) {
                s.StartGdi = _gdi[0];
                s.EndGdi = _gdi[_gdi.Count - 1];
                uint peak = 0;
                foreach (var v in _gdi) { if (v > peak) peak = v; }
                s.PeakGdi = peak;
                s.GdiDelta = (int)s.EndGdi - (int)s.StartGdi;
            }
            if (_user.Count > 0) {
                s.StartUser = _user[0];
                s.EndUser = _user[_user.Count - 1];
                uint peak = 0;
                foreach (var v in _user) { if (v > peak) peak = v; }
                s.PeakUser = peak;
            }
            if (_threads.Count > 0) {
                double sum = 0; int peak = 0;
                foreach (var v in _threads) { sum += v; if (v > peak) peak = v; }
                s.AvgThreads = Math.Round(sum / _threads.Count, 2);
                s.PeakThreads = peak;
            }
            return s;
        }

        public void Dispose() {
            _stop = true;
            if (_thread != null && _thread.IsAlive) _thread.Join(500);
        }
    }

    public static class Native {
        private delegate bool EnumWindowsProc(IntPtr hWnd, IntPtr lParam);

        [StructLayout(LayoutKind.Sequential)]
        private struct MOUSEINPUT {
            public int dx;
            public int dy;
            public uint mouseData;
            public uint dwFlags;
            public uint time;
            public IntPtr dwExtraInfo;
        }

        [StructLayout(LayoutKind.Sequential)]
        private struct KEYBDINPUT {
            public ushort wVk;
            public ushort wScan;
            public uint dwFlags;
            public uint time;
            public IntPtr dwExtraInfo;
        }

        [StructLayout(LayoutKind.Explicit)]
        private struct INPUTUNION {
            [FieldOffset(0)] public MOUSEINPUT mi;
            [FieldOffset(0)] public KEYBDINPUT ki;
        }

        [StructLayout(LayoutKind.Sequential)]
        private struct INPUT {
            public uint type;
            public INPUTUNION u;
        }

        private const uint INPUT_MOUSE = 0;
        private const uint INPUT_KEYBOARD = 1;
        private const uint KEYEVENTF_KEYUP = 0x0002;
        private const uint KEYEVENTF_UNICODE = 0x0004;
        private const uint MOUSEEVENTF_MOVE = 0x0001;
        private const uint MOUSEEVENTF_LEFTDOWN = 0x0002;
        private const uint MOUSEEVENTF_LEFTUP = 0x0004;
        private const uint MOUSEEVENTF_WHEEL = 0x0800;
        private const uint MOUSEEVENTF_VIRTUALDESK = 0x4000;
        private const uint MOUSEEVENTF_ABSOLUTE = 0x8000;

        [DllImport("user32.dll")]
        private static extern IntPtr SetThreadDpiAwarenessContext(IntPtr dpiContext);

        private static readonly IntPtr DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2 = new IntPtr(-4);

        [DllImport("user32.dll")]
        public static extern uint GetGuiResources(IntPtr hProcess, uint uiFlags);

        [DllImport("user32.dll")]
        private static extern bool EnumWindows(EnumWindowsProc lpEnumFunc, IntPtr lParam);

        [DllImport("user32.dll", CharSet = CharSet.Unicode)]
        private static extern int GetClassNameW(IntPtr hWnd, StringBuilder lpClassName, int nMaxCount);

        [DllImport("user32.dll")]
        private static extern bool IsWindowVisible(IntPtr hWnd);

        [DllImport("user32.dll")]
        private static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint lpdwProcessId);

        [DllImport("user32.dll")]
        private static extern bool GetWindowRect(IntPtr hWnd, out RECT lpRect);

        [DllImport("user32.dll")]
        private static extern uint GetDpiForWindow(IntPtr hwnd);

        [DllImport("user32.dll")]
        private static extern int GetSystemMetrics(int nIndex);

        [DllImport("user32.dll")]
        private static extern uint SendInput(uint nInputs, INPUT[] pInputs, int cbSize);

        [DllImport("user32.dll")]
        private static extern int GetWindowRgn(IntPtr hWnd, IntPtr hRgn);

        [DllImport("gdi32.dll")]
        private static extern IntPtr CreateRectRgn(int x1, int y1, int x2, int y2);

        [DllImport("gdi32.dll")]
        private static extern bool DeleteObject(IntPtr hObject);

        [DllImport("gdi32.dll")]
        private static extern uint GetRegionData(IntPtr hRgn, uint dwCount, byte[] lpRgnData);

        [DllImport("dwmapi.dll")]
        private static extern int DwmGetCompositionTimingInfo(IntPtr hwnd, ref DWM_TIMING_INFO pTimingInfo);

        public static List<RECT> GetWindowRegionRects(IntPtr hwnd, RECT winRect) {
            IntPtr prevDpi = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            var list = new List<RECT>();
            IntPtr hrgn = CreateRectRgn(0, 0, 0, 0);
            if (hrgn == IntPtr.Zero) {
                SetThreadDpiAwarenessContext(prevDpi);
                return list;
            }
            try {
                int rtype = GetWindowRgn(hwnd, hrgn);
                if (rtype == 0) {
                    list.Add(winRect);
                    return list;
                }
                uint bytes = GetRegionData(hrgn, 0, null);
                if (bytes < 32) {
                    list.Add(winRect);
                    return list;
                }
                byte[] buf = new byte[bytes];
                if (GetRegionData(hrgn, bytes, buf) == 0) {
                    list.Add(winRect);
                    return list;
                }
                int count = BitConverter.ToInt32(buf, 8);
                int offset = 32;
                for (int i = 0; i < count && offset + 16 <= buf.Length; i++, offset += 16) {
                    int l = BitConverter.ToInt32(buf, offset) + winRect.Left;
                    int t = BitConverter.ToInt32(buf, offset + 4) + winRect.Top;
                    int r = BitConverter.ToInt32(buf, offset + 8) + winRect.Left;
                    int b = BitConverter.ToInt32(buf, offset + 12) + winRect.Top;
                    list.Add(new RECT { Left = l, Top = t, Right = r, Bottom = b });
                }
            } finally {
                DeleteObject(hrgn);
                SetThreadDpiAwarenessContext(prevDpi);
            }
            if (list.Count == 0) list.Add(winRect);
            return list;
        }

        public static DWM_TIMING_INFO GetDwmTiming() {
            var info = new DWM_TIMING_INFO();
            info.cbSize = (uint)Marshal.SizeOf(typeof(DWM_TIMING_INFO));
            int hr = DwmGetCompositionTimingInfo(IntPtr.Zero, ref info);
            if (hr != 0) {
                throw new COMException("DwmGetCompositionTimingInfo failed", hr);
            }
            return info;
        }

        public static WindowSnapshot FindVisibleWindowByClass(int pid, string className) {
            IntPtr prevDpi = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            try {
                WindowSnapshot found = null;
                EnumWindows((h, _) => {
                    if (!IsWindowVisible(h)) return true;
                    uint wpid;
                    GetWindowThreadProcessId(h, out wpid);
                    if ((int)wpid != pid) return true;
                    var sb = new StringBuilder(128);
                    int n = GetClassNameW(h, sb, sb.Capacity);
                    if (n > 0 && string.Equals(sb.ToString(), className, StringComparison.Ordinal)) {
                        RECT r;
                        if (GetWindowRect(h, out r) && (r.Right - r.Left) > 2 && (r.Bottom - r.Top) > 2) {
                            uint dpi = GetDpiForWindow(h);
                            found = new WindowSnapshot {
                                Hwnd = h,
                                Rect = r,
                                DpiScale = dpi > 0 ? dpi / 96.0 : 1.0
                            };
                            return false;
                        }
                    }
                    return true;
                }, IntPtr.Zero);
                return found;
            } finally {
                SetThreadDpiAwarenessContext(prevDpi);
            }
        }

        private static void ToAbsoluteVirtual(int px, int py, out int ax, out int ay) {
            IntPtr prevDpi = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            try {
                int vx = GetSystemMetrics(76); // SM_XVIRTUALSCREEN
                int vy = GetSystemMetrics(77); // SM_YVIRTUALSCREEN
                int vw = Math.Max(1, GetSystemMetrics(78)); // SM_CXVIRTUALSCREEN
                int vh = Math.Max(1, GetSystemMetrics(79)); // SM_CYVIRTUALSCREEN
                ax = (int)Math.Round(((px - vx) + 0.5) * 65535.0 / vw);
                ay = (int)Math.Round(((py - vy) + 0.5) * 65535.0 / vh);
            } finally {
                SetThreadDpiAwarenessContext(prevDpi);
            }
        }

        public static void MoveCursor(int x, int y) {
            int ax, ay;
            ToAbsoluteVirtual(x, y, out ax, out ay);
            var inp = new INPUT { type = INPUT_MOUSE };
            inp.u.mi = new MOUSEINPUT {
                dx = ax,
                dy = ay,
                dwFlags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK
            };
            SendInput(1, new[] { inp }, Marshal.SizeOf(typeof(INPUT)));
        }

        public static void LeftDown(int x, int y) {
            MoveCursor(x, y);
            var inp = new INPUT { type = INPUT_MOUSE };
            inp.u.mi = new MOUSEINPUT { dwFlags = MOUSEEVENTF_LEFTDOWN };
            SendInput(1, new[] { inp }, Marshal.SizeOf(typeof(INPUT)));
        }

        public static void LeftUp(int x, int y) {
            MoveCursor(x, y);
            var inp = new INPUT { type = INPUT_MOUSE };
            inp.u.mi = new MOUSEINPUT { dwFlags = MOUSEEVENTF_LEFTUP };
            SendInput(1, new[] { inp }, Marshal.SizeOf(typeof(INPUT)));
        }

        public static void LeftClick(int x, int y) {
            MoveCursor(x, y);
            Thread.Sleep(25);
            var down = new INPUT { type = INPUT_MOUSE };
            down.u.mi = new MOUSEINPUT { dwFlags = MOUSEEVENTF_LEFTDOWN };
            var up = new INPUT { type = INPUT_MOUSE };
            up.u.mi = new MOUSEINPUT { dwFlags = MOUSEEVENTF_LEFTUP };
            SendInput(2, new[] { down, up }, Marshal.SizeOf(typeof(INPUT)));
        }

        public static void MouseWheel(int delta) {
            var inp = new INPUT { type = INPUT_MOUSE };
            inp.u.mi = new MOUSEINPUT {
                mouseData = unchecked((uint)delta),
                dwFlags = MOUSEEVENTF_WHEEL
            };
            SendInput(1, new[] { inp }, Marshal.SizeOf(typeof(INPUT)));
        }

        public static void KeyDown(ushort vk) {
            var inp = new INPUT { type = INPUT_KEYBOARD };
            inp.u.ki = new KEYBDINPUT { wVk = vk };
            SendInput(1, new[] { inp }, Marshal.SizeOf(typeof(INPUT)));
        }

        public static void KeyUp(ushort vk) {
            var inp = new INPUT { type = INPUT_KEYBOARD };
            inp.u.ki = new KEYBDINPUT { wVk = vk, dwFlags = KEYEVENTF_KEYUP };
            SendInput(1, new[] { inp }, Marshal.SizeOf(typeof(INPUT)));
        }

        public static void KeyTap(ushort vk) {
            KeyDown(vk);
            Thread.Sleep(15);
            KeyUp(vk);
        }

        public static void KeyChord(ushort[] mods, ushort vk) {
            foreach (var m in mods) KeyDown(m);
            Thread.Sleep(20);
            KeyTap(vk);
            Thread.Sleep(20);
            for (int i = mods.Length - 1; i >= 0; i--) KeyUp(mods[i]);
        }

        public static void SendText(string text) {
            var list = new List<INPUT>(text.Length * 2);
            foreach (char ch in text) {
                var down = new INPUT { type = INPUT_KEYBOARD };
                down.u.ki = new KEYBDINPUT { wScan = ch, dwFlags = KEYEVENTF_UNICODE };
                var up = new INPUT { type = INPUT_KEYBOARD };
                up.u.ki = new KEYBDINPUT { wScan = ch, dwFlags = KEYEVENTF_UNICODE | KEYEVENTF_KEYUP };
                list.Add(down);
                list.Add(up);
            }
            if (list.Count > 0) {
                SendInput((uint)list.Count, list.ToArray(), Marshal.SizeOf(typeof(INPUT)));
            }
        }
    }
}
'@

if (-not ('MacDockBench.Native' -as [type])) {
    Add-Type -TypeDefinition $NativeSource -Language CSharp
}

function Wait-ForWindow {
    param(
        [int]$TargetPid,
        [string]$ClassName,
        [int]$TimeoutMs = 4000
    )
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    while ($sw.ElapsedMilliseconds -lt $TimeoutMs) {
        $w = [MacDockBench.Native]::FindVisibleWindowByClass($TargetPid, $ClassName)
        if ($null -ne $w) { return $w }
        Start-Sleep -Milliseconds 30
    }
    return $null
}

function Wait-ForWindowGone {
    param(
        [int]$TargetPid,
        [string]$ClassName,
        [int]$TimeoutMs = 2000
    )
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    while ($sw.ElapsedMilliseconds -lt $TimeoutMs) {
        $w = [MacDockBench.Native]::FindVisibleWindowByClass($TargetPid, $ClassName)
        if ($null -eq $w) { return $true }
        Start-Sleep -Milliseconds 30
    }
    return $false
}

function Discover-UiTargets {
    param([int]$TargetPid)
    $barWin = Wait-ForWindow -TargetPid $TargetPid -ClassName 'MacDockMenuBar' -TimeoutMs 4000
    if ($null -eq $barWin) { throw 'MacDockMenuBar not found during target discovery' }
    $dpi = $barWin.DpiScale
    $barY = [int](($barWin.Rect.Top + $barWin.Rect.Bottom) / 2)

    $appsPt = $null
    $ccPt = $null

    # Probe leftward along the right side of the Menu Bar until we identify Spotlight (~660 DIP, height < 150 DIP),
    # Launchpad (height >= 200 DIP, even at 666 DIP width on 1920x1080@150%), or Control Center (345..384 DIP)
    for ($dipOff = 80.0; $dipOff -le 260.0; $dipOff += 14.0) {
        $px = $barWin.Rect.Right - [int][math]::Round($dipOff * $dpi)
        [MacDockBench.Native]::LeftClick($px, $barY)
        $fw = Wait-ForWindow -TargetPid $TargetPid -ClassName 'MacDockFlyout' -TimeoutMs 600
        if ($null -ne $fw) {
            $wDip = ($fw.Rect.Right - $fw.Rect.Left) / $fw.DpiScale
            $hDip = ($fw.Rect.Bottom - $fw.Rect.Top) / $fw.DpiScale
            [MacDockBench.Native]::KeyTap(0x1B)
            [void](Wait-ForWindowGone -TargetPid $TargetPid -ClassName 'MacDockFlyout' -TimeoutMs 1200)
            Start-Sleep -Milliseconds 120
            if ($wDip -ge 700.0 -or ($wDip -ge 550.0 -and $hDip -ge 200.0)) {
                $appsPt = @{ X = $px; Y = $barY }
                $ccPt = @{ X = $px - [int][math]::Round(37.0 * $dpi); Y = $barY }
                break
            } elseif ($wDip -ge 620.0 -and $wDip -le 695.0 -and $hDip -lt 150.0) {
                $appsPt = @{ X = $px - [int][math]::Round(36.0 * $dpi); Y = $barY }
                $ccPt = @{ X = $px - [int][math]::Round(72.0 * $dpi); Y = $barY }
                break
            } elseif ($wDip -ge 345.0 -and $wDip -le 384.0) {
                $ccPt = @{ X = $px; Y = $barY }
                $appsPt = @{ X = $px + [int][math]::Round(37.0 * $dpi); Y = $barY }
                break
            }
        }
    }
    if ($null -eq $ccPt -or $null -eq $appsPt) {
        throw 'Failed to locate MenuBar ControlCenter / Launchpad targets'
    }

    $dockWin = Wait-ForWindow -TargetPid $TargetPid -ClassName 'MacDockGpuWnd' -TimeoutMs 3000
    if ($null -eq $dockWin) { throw 'MacDockGpuWnd not found during target discovery' }
    $rgnRects = [MacDockBench.Native]::GetWindowRegionRects($dockWin.Hwnd, $dockWin.Rect)
    $sortedByWidth = @($rgnRects | Sort-Object { $_.Right - $_.Left } -Descending)
    $mainPlate = $sortedByWidth[0]
    $sortedByRight = @($rgnRects | Sort-Object { $_.Right } -Descending)
    $rightWing = $sortedByRight[0]
    $snipPt = if ($rgnRects.Count -ge 2 -and $rightWing.Left -gt $mainPlate.Left) {
        @{
            X = [int](($rightWing.Left + $rightWing.Right) / 2)
            Y = [int](($rightWing.Top + $rightWing.Bottom) / 2)
        }
    } else {
        $null
    }

    return [ordered]@{
        BarRect   = $barWin.Rect
        DpiScale  = $dpi
        AppsPt    = $appsPt
        CcPt      = $ccPt
        MainPlate = $mainPlate
        SnipPt    = $snipPt
    }
}

function Get-SnippingToolResidency {
    $names = @('SnippingTool', 'ScreenClippingHost', 'ScreenSketch')
    $procs = @(Get-Process -Name $names -ErrorAction SilentlyContinue)
    $wsMb = 0.0
    foreach ($p in $procs) {
        $wsMb += ($p.WorkingSet64 / 1MB)
    }
    return [ordered]@{
        process_count  = $procs.Count
        working_set_mb = [math]::Round($wsMb, 2)
        processes      = @($procs | ForEach-Object { $_.ProcessName + ':' + $_.Id })
    }
}

function Invoke-GuiCliCapture {
    param(
        [string]$ExePath,
        [string[]]$Arguments,
        [string]$TempDir,
        [string]$Tag
    )
    $stdoutFile = Join-Path $TempDir "${Tag}_stdout.txt"
    $stderrFile = Join-Path $TempDir "${Tag}_stderr.txt"
    $proc = Start-Process -FilePath $ExePath -ArgumentList $Arguments -Wait -PassThru `
        -RedirectStandardOutput $stdoutFile -RedirectStandardError $stderrFile
    $stdout = if (Test-Path $stdoutFile) { Get-Content -Raw -Path $stdoutFile } else { '' }
    $stderr = if (Test-Path $stderrFile) { Get-Content -Raw -Path $stderrFile } else { '' }
    if ($proc.ExitCode -ne 0) {
        throw "$ExePath $($Arguments -join ' ') failed with exit code $($proc.ExitCode). stderr: $stderr"
    }
    return [ordered]@{
        exit_code = $proc.ExitCode
        stdout    = $stdout
        stderr    = $stderr
    }
}

function Invoke-SharedWorkload {
    param(
        [int]$TargetPid,
        [hashtable]$Targets
    )
    $dwmStart = [MacDockBench.Native]::GetDwmTiming()
    $sampler = [MacDockBench.ProcessSampler]::new($TargetPid, 100)
    $sampler.Start()
    try {
        # Leg A: Dock hover sweep across main Dock plate
        $r = $Targets.MainPlate
        $y = [int](($r.Top + $r.Bottom) / 2)
        $x0 = $r.Left + [int](($r.Right - $r.Left) * 0.12)
        $x1 = $r.Right - [int](($r.Right - $r.Left) * 0.12)
        for ($i = 0; $i -le 24; $i++) {
            $x = [int]($x0 + ($x1 - $x0) * ($i / 24.0))
            [MacDockBench.Native]::MoveCursor($x, $y)
            Start-Sleep -Milliseconds 16
        }
        for ($i = 24; $i -ge 0; $i--) {
            $x = [int]($x0 + ($x1 - $x0) * ($i / 24.0))
            [MacDockBench.Native]::MoveCursor($x, $y)
            Start-Sleep -Milliseconds 16
        }
        $cx = [int](($r.Left + $r.Right) / 2)
        $cy = [int]($r.Top - 220)
        [MacDockBench.Native]::MoveCursor($cx, $cy)
        Start-Sleep -Milliseconds 200

        # Leg B: Control Center (MenuBar Item::Net) -> Bluetooth sub-panel -> Esc -> Esc
        [MacDockBench.Native]::LeftClick($Targets.CcPt.X, $Targets.CcPt.Y)
        $ccWin = Wait-ForWindow -TargetPid $TargetPid -ClassName 'MacDockFlyout' -TimeoutMs 3000
        if ($null -eq $ccWin) { throw 'Control Center MacDockFlyout did not open' }
        Start-Sleep -Milliseconds 260
        $btX = $ccWin.Rect.Left + [int][math]::Round((13.0 + 12.0 + 159.0 + 4.0 + 85.0) * $ccWin.DpiScale)
        $btY = $ccWin.Rect.Top + [int][math]::Round((13.0 + 12.0 + 28.0) * $ccWin.DpiScale)
        [MacDockBench.Native]::LeftClick($btX, $btY)
        Start-Sleep -Milliseconds 480
        [MacDockBench.Native]::KeyTap(0x1B) # Esc -> Page::Main
        Start-Sleep -Milliseconds 180
        [MacDockBench.Native]::KeyTap(0x1B) # Esc -> Close
        [void](Wait-ForWindowGone -TargetPid $TargetPid -ClassName 'MacDockFlyout' -TimeoutMs 1500)
        Start-Sleep -Milliseconds 150

        # Leg C: Launchpad (MenuBar Item::Apps) -> type "code" -> wheel scroll -> Esc -> Esc
        [MacDockBench.Native]::LeftClick($Targets.AppsPt.X, $Targets.AppsPt.Y)
        $lpWin = Wait-ForWindow -TargetPid $TargetPid -ClassName 'MacDockFlyout' -TimeoutMs 3000
        if ($null -eq $lpWin) { throw 'Launchpad MacDockFlyout did not open' }
        Start-Sleep -Milliseconds 280
        [MacDockBench.Native]::SendText('code')
        Start-Sleep -Milliseconds 260
        $lpCx = [int](($lpWin.Rect.Left + $lpWin.Rect.Right) / 2)
        $lpCy = [int](($lpWin.Rect.Top + $lpWin.Rect.Bottom) / 2)
        [MacDockBench.Native]::MoveCursor($lpCx, $lpCy)
        for ($w = 0; $w -lt 4; $w++) {
            [MacDockBench.Native]::MouseWheel(-120)
            Start-Sleep -Milliseconds 35
        }
        for ($w = 0; $w -lt 4; $w++) {
            [MacDockBench.Native]::MouseWheel(120)
            Start-Sleep -Milliseconds 35
        }
        [MacDockBench.Native]::KeyTap(0x1B) # Esc -> Clear search
        Start-Sleep -Milliseconds 160
        [MacDockBench.Native]::KeyTap(0x1B) # Esc -> Close Launchpad
        [void](Wait-ForWindowGone -TargetPid $TargetPid -ClassName 'MacDockFlyout' -TimeoutMs 1500)
        Start-Sleep -Milliseconds 150

        # Leg D: Snip overlay (Dock right-wing Snip button) -> drag -> Esc (no clipboard/disk pollution)
        if ($null -eq $Targets.SnipPt) { throw 'Dock right-wing Snip button region not found' }
        [MacDockBench.Native]::LeftClick($Targets.SnipPt.X, $Targets.SnipPt.Y)
        $snipWin = Wait-ForWindow -TargetPid $TargetPid -ClassName 'MacDockSnip' -TimeoutMs 3000
        if ($null -eq $snipWin) { throw 'Snip overlay MacDockSnip did not open' }
        Start-Sleep -Milliseconds 140
        $sx0 = $snipWin.Rect.Left + [int](($snipWin.Rect.Right - $snipWin.Rect.Left) * 0.35)
        $sy0 = $snipWin.Rect.Top + [int](($snipWin.Rect.Bottom - $snipWin.Rect.Top) * 0.35)
        $sx1 = $snipWin.Rect.Left + [int](($snipWin.Rect.Right - $snipWin.Rect.Left) * 0.62)
        $sy1 = $snipWin.Rect.Top + [int](($snipWin.Rect.Bottom - $snipWin.Rect.Top) * 0.62)
        [MacDockBench.Native]::LeftDown($sx0, $sy0)
        for ($i = 1; $i -le 18; $i++) {
            $mx = [int]($sx0 + ($sx1 - $sx0) * ($i / 18.0))
            $my = [int]($sy0 + ($sy1 - $sy0) * ($i / 18.0))
            [MacDockBench.Native]::MoveCursor($mx, $my)
            Start-Sleep -Milliseconds 16
        }
        [MacDockBench.Native]::KeyTap(0x1B) # Cancel drag cleanly
        Start-Sleep -Milliseconds 60
        [MacDockBench.Native]::LeftUp($sx1, $sy1)
        [void](Wait-ForWindowGone -TargetPid $TargetPid -ClassName 'MacDockSnip' -TimeoutMs 1500)
        Start-Sleep -Milliseconds 150
    } finally {
        $summary = $sampler.StopAndSummarize()
        $sampler.Dispose()
    }
    $dwmEnd = [MacDockBench.Native]::GetDwmTiming()
    $hz = if ($dwmEnd.rateRefresh.Denominator -gt 0) {
        [math]::Round($dwmEnd.rateRefresh.Numerator / [double]$dwmEnd.rateRefresh.Denominator, 2)
    } else { 0.0 }
    return [ordered]@{
        process = $summary
        dwm     = [ordered]@{
            refresh_hz          = $hz
            refreshes           = [int64]($dwmEnd.cRefresh - $dwmStart.cRefresh)
            frames_submitted    = [int64]($dwmEnd.cFrameSubmitted - $dwmStart.cFrameSubmitted)
            frames_presented    = [int64]($dwmEnd.cFramesAvailable - $dwmStart.cFramesAvailable)
            frames_complete     = [int64]($dwmEnd.cFramesComplete - $dwmStart.cFramesComplete)
            frames_dropped      = [int64]($dwmEnd.cFramesDropped - $dwmStart.cFramesDropped)
            frames_missed       = [int64]($dwmEnd.cFramesMissed - $dwmStart.cFramesMissed)
            refreshes_presented = [int64]($dwmEnd.cRefreshesPresented - $dwmStart.cRefreshesPresented)
        }
    }
}

function Invoke-WifiSubpanelLeg {
    param(
        [int]$TargetPid,
        [hashtable]$Targets
    )
    $dwmStart = [MacDockBench.Native]::GetDwmTiming()
    $sampler = [MacDockBench.ProcessSampler]::new($TargetPid, 100)
    $sampler.Start()
    try {
        [MacDockBench.Native]::LeftClick($Targets.CcPt.X, $Targets.CcPt.Y)
        $ccWin = Wait-ForWindow -TargetPid $TargetPid -ClassName 'MacDockFlyout' -TimeoutMs 3000
        if ($null -eq $ccWin) { throw 'Control Center MacDockFlyout did not open for Wi-Fi leg' }
        Start-Sleep -Milliseconds 260
        $wifiX = $ccWin.Rect.Left + [int][math]::Round((13.0 + 12.0 + 85.0) * $ccWin.DpiScale)
        $wifiY = $ccWin.Rect.Top + [int][math]::Round((13.0 + 12.0 + 28.0) * $ccWin.DpiScale)
        [MacDockBench.Native]::LeftClick($wifiX, $wifiY)
        Start-Sleep -Milliseconds 1200
        [MacDockBench.Native]::KeyTap(0x1B) # Esc -> Page::Main
        Start-Sleep -Milliseconds 180
        [MacDockBench.Native]::KeyTap(0x1B) # Esc -> Close
        [void](Wait-ForWindowGone -TargetPid $TargetPid -ClassName 'MacDockFlyout' -TimeoutMs 1500)
        Start-Sleep -Milliseconds 150
    } finally {
        $summary = $sampler.StopAndSummarize()
        $sampler.Dispose()
    }
    $dwmEnd = [MacDockBench.Native]::GetDwmTiming()
    $hz = if ($dwmEnd.rateRefresh.Denominator -gt 0) {
        [math]::Round($dwmEnd.rateRefresh.Numerator / [double]$dwmEnd.rateRefresh.Denominator, 2)
    } else { 0.0 }
    return [ordered]@{
        process = $summary
        dwm     = [ordered]@{
            refresh_hz          = $hz
            refreshes           = [int64]($dwmEnd.cRefresh - $dwmStart.cRefresh)
            frames_submitted    = [int64]($dwmEnd.cFrameSubmitted - $dwmStart.cFrameSubmitted)
            frames_presented    = [int64]($dwmEnd.cFramesAvailable - $dwmStart.cFramesAvailable)
            frames_complete     = [int64]($dwmEnd.cFramesComplete - $dwmStart.cFramesComplete)
            frames_dropped      = [int64]($dwmEnd.cFramesDropped - $dwmStart.cFramesDropped)
            frames_missed       = [int64]($dwmEnd.cFramesMissed - $dwmStart.cFramesMissed)
            refreshes_presented = [int64]($dwmEnd.cRefreshesPresented - $dwmStart.cRefreshesPresented)
        }
    }
}

function Measure-MacDockRun {
    param(
        [string]$Label,
        [string]$ExePath,
        [bool]$RunWifiLeg
    )
    if (-not (Test-Path $ExePath)) {
        throw "Executable not found: $ExePath"
    }
    $tempAppData = Join-Path $env:TEMP ("macdock_appdata_" + $Label + "_" + $PID)
    $cfgDir = Join-Path $tempAppData 'MacDock-Preview-V2'
    New-Item -ItemType Directory -Force -Path $cfgDir | Out-Null
    # Seed minimal ConfigVersion=2 file so both runs use identical default settings
    [System.IO.File]::WriteAllText((Join-Path $cfgDir 'config.json'), '{"ConfigVersion":2}')

    $origAppData = $env:APPDATA
    $proc = $null
    $idleSummary = $null
    $snippingResidency = $null
    $activeWorkload = $null
    $wifiLeg = $null

    $env:APPDATA = $tempAppData
    try {
        $proc = Start-Process -FilePath $ExePath -PassThru
        $dockWin = Wait-ForWindow -TargetPid $proc.Id -ClassName 'MacDockGpuWnd' -TimeoutMs 12000
        if ($null -eq $dockWin) {
            throw "$Label failed to create visible MacDockGpuWnd within 12s"
        }
        Start-Sleep -Seconds $WarmupSeconds

        # 1. Idle (10s)
        $idleSampler = [MacDockBench.ProcessSampler]::new($proc.Id, 250)
        $idleSampler.Start()
        Start-Sleep -Seconds $IdleSeconds
        $idleSummary = $idleSampler.StopAndSummarize()
        $idleSampler.Dispose()
        $snippingResidency = Get-SnippingToolResidency

        # Discover exact MenuBar & Dock wing UI targets before timed active workload
        $targets = Discover-UiTargets -TargetPid $proc.Id

        # 2. Shared Active Workload
        $activeWorkload = Invoke-SharedWorkload -TargetPid $proc.Id -Targets $targets

        # 3. Upgraded Wi-Fi Sub-Panel Leg
        if ($RunWifiLeg) {
            $wifiLeg = Invoke-WifiSubpanelLeg -TargetPid $proc.Id -Targets $targets
        }
    } finally {
        if ($null -ne $proc) {
            try {
                if (-not $proc.HasExited) {
                    Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
                    $proc.WaitForExit(4000) | Out-Null
                }
            } catch {}
        }
        # Always run `--restore` while APPDATA still points at this run's isolated dir
        try {
            Start-Process -FilePath $ExePath -ArgumentList '--restore' -Wait -ErrorAction SilentlyContinue | Out-Null
        } catch {}
        $env:APPDATA = $origAppData
        Remove-Item -Path $tempAppData -Recurse -Force -ErrorAction SilentlyContinue
    }

    return [ordered]@{
        label              = $Label
        exe                = $ExePath
        idle               = $idleSummary
        snipping_residency = $snippingResidency
        active_shared      = $activeWorkload
        wifi_subpanel      = $wifiLeg
    }
}

$baselineWorktree = Join-Path $env:TEMP 'macdock_baseline_fa2cb7e'
$baselineTarget = Join-Path $env:TEMP 'macdock_baseline_target'
$baselineExe = Join-Path $baselineTarget 'release\macdock.exe'
$upgradedExe = Join-Path $RepoRoot 'target\release\macdock.exe'

$preRunSnipping = Get-SnippingToolResidency

try {
    if (-not $SkipBaselineBuild) {
        if (Test-Path $baselineWorktree) {
            git -C $RepoRoot worktree remove --force $baselineWorktree 2>$null | Out-Null
            if (Test-Path $baselineWorktree) {
                Remove-Item -Path $baselineWorktree -Recurse -Force
            }
        }
        Write-Host "[bench] Creating baseline git worktree at $BaselineCommit -> $baselineWorktree"
        git -C $RepoRoot worktree add --detach $baselineWorktree $BaselineCommit | Out-Null
        if ($LASTEXITCODE -ne 0) { throw "git worktree add failed for $BaselineCommit" }

        $envSavedTarget = $env:CARGO_TARGET_DIR
        $env:CARGO_TARGET_DIR = $baselineTarget
        try {
            Write-Host "[bench] Building baseline ($BaselineCommit) release binary..."
            Push-Location $baselineWorktree
            try {
                cargo build --release
                if ($LASTEXITCODE -ne 0) { throw 'Baseline cargo build --release failed' }
            } finally {
                Pop-Location
            }
        } finally {
            if ($null -eq $envSavedTarget) {
                Remove-Item Env:CARGO_TARGET_DIR -ErrorAction SilentlyContinue
            } else {
                $env:CARGO_TARGET_DIR = $envSavedTarget
            }
        }
    }

    if (-not $SkipUpgradedBuild) {
        Write-Host "[bench] Building upgraded release binary..."
        Push-Location $RepoRoot
        try {
            cargo build --release
            if ($LASTEXITCODE -ne 0) { throw 'Upgraded cargo build --release failed' }
        } finally {
            Pop-Location
        }
    }

    $cliTempDir = Join-Path $OutDir 'cli_tmp'
    New-Item -ItemType Directory -Force -Path $cliTempDir | Out-Null
    $verifyDir = Join-Path $OutDir 'verify_surfaces'

    $origAppDataCli = $env:APPDATA
    $cliAppData = Join-Path $env:TEMP ("macdock_cli_appdata_" + $PID)
    New-Item -ItemType Directory -Force -Path $cliAppData | Out-Null
    $env:APPDATA = $cliAppData
    try {
        Write-Host "[bench] Running upgraded --verify-surfaces..."
        $verifyRes = Invoke-GuiCliCapture -ExePath $upgradedExe -Arguments @('--verify-surfaces', $verifyDir) -TempDir $cliTempDir -Tag 'verify_surfaces'
        Write-Host "[bench] Running upgraded --bench (120 GPU frames/surface)..."
        $benchRes = Invoke-GuiCliCapture -ExePath $upgradedExe -Arguments @('--bench') -TempDir $cliTempDir -Tag 'bench'
    } finally {
        $env:APPDATA = $origAppDataCli
        Remove-Item -Path $cliAppData -Recurse -Force -ErrorAction SilentlyContinue
    }

    $verifyJson = $verifyRes.stdout | ConvertFrom-Json
    $benchJson = $benchRes.stdout | ConvertFrom-Json

    Write-Host "[bench] Running E2E benchmark on baseline ($BaselineCommit)..."
    $baselineRun = Measure-MacDockRun -Label "baseline_$BaselineCommit" -ExePath $baselineExe -RunWifiLeg $false

    Write-Host "[bench] Running E2E benchmark on upgraded build..."
    $upgradedRun = Measure-MacDockRun -Label 'upgraded' -ExePath $upgradedExe -RunWifiLeg $true

    $report = [ordered]@{
        generated_utc        = (Get-Date).ToUniversalTime().ToString('o')
        os                   = (Get-CimInstance Win32_OperatingSystem | Select-Object -ExpandProperty Caption)
        cpu                  = (Get-CimInstance Win32_Processor | Select-Object -First 1 -ExpandProperty Name)
        baseline_commit      = $BaselineCommit
        idle_seconds         = $IdleSeconds
        pre_run_snipping     = $preRunSnipping
        baseline             = $baselineRun
        upgraded             = $upgradedRun
        upgraded_gpu_bench   = $benchJson
        upgraded_verify_surf = $verifyJson
    }

    $jsonPath = Join-Path $OutDir 'bench_report.json'
    $report | ConvertTo-Json -Depth 8 | Set-Content -Path $jsonPath -Encoding UTF8

    $bIdle = $baselineRun.idle
    $uIdle = $upgradedRun.idle
    $bAct = $baselineRun.active_shared.process
    $uAct = $upgradedRun.active_shared.process
    $bDwm = $baselineRun.active_shared.dwm
    $uDwm = $upgradedRun.active_shared.dwm
    $uWifi = $upgradedRun.wifi_subpanel.process

    $md = New-Object System.Text.StringBuilder
    [void]$md.AppendLine('# MacDock Windows 11 Before/After Benchmark Report')
    [void]$md.AppendLine()
    [void]$md.AppendLine("- Generated (UTC): $($report.generated_utc)")
    [void]$md.AppendLine("- OS: $($report.os)")
    [void]$md.AppendLine("- CPU: $($report.cpu)")
    [void]$md.AppendLine("- Baseline Commit: ``$BaselineCommit``")
    [void]$md.AppendLine()
    [void]$md.AppendLine('## 1. E2E Process & Resource Comparison (Baseline vs Upgraded)')
    [void]$md.AppendLine()
    [void]$md.AppendLine('| Metric | Baseline (' + $BaselineCommit + ') | Upgraded | Delta |')
    [void]$md.AppendLine('| :--- | ---: | ---: | ---: |')
    [void]$md.AppendLine(("| Idle Avg CPU (%) | {0:N2}% | {1:N2}% | {2:+0.00;-0.00;0.00}% |" -f $bIdle.AvgCpuPct, $uIdle.AvgCpuPct, ($uIdle.AvgCpuPct - $bIdle.AvgCpuPct)))
    [void]$md.AppendLine(("| Idle Avg Working Set (MB) | {0:N2} | {1:N2} | {2:+0.00;-0.00;0.00} |" -f $bIdle.AvgWorkingSetMb, $uIdle.AvgWorkingSetMb, ($uIdle.AvgWorkingSetMb - $bIdle.AvgWorkingSetMb)))
    [void]$md.AppendLine(("| Idle Avg Private Bytes (MB) | {0:N2} | {1:N2} | {2:+0.00;-0.00;0.00} |" -f $bIdle.AvgPrivateMb, $uIdle.AvgPrivateMb, ($uIdle.AvgPrivateMb - $bIdle.AvgPrivateMb)))
    [void]$md.AppendLine(("| Idle Peak GDI Objects | {0} | {1} | {2:+0;-0;0} |" -f $bIdle.PeakGdi, $uIdle.PeakGdi, ([int]$uIdle.PeakGdi - [int]$bIdle.PeakGdi)))
    [void]$md.AppendLine(("| Idle Peak USER Objects | {0} | {1} | {2:+0;-0;0} |" -f $bIdle.PeakUser, $uIdle.PeakUser, ([int]$uIdle.PeakUser - [int]$bIdle.PeakUser)))
    [void]$md.AppendLine(("| Idle Avg Threads | {0:N1} | {1:N1} | {2:+0.0;-0.0;0.0} |" -f $bIdle.AvgThreads, $uIdle.AvgThreads, ($uIdle.AvgThreads - $bIdle.AvgThreads)))
    [void]$md.AppendLine(("| SnippingTool/Host BG Count | {0} | {1} | {2:+0;-0;0} |" -f $baselineRun.snipping_residency.process_count, $upgradedRun.snipping_residency.process_count, ($upgradedRun.snipping_residency.process_count - $baselineRun.snipping_residency.process_count)))
    [void]$md.AppendLine(("| SnippingTool/Host BG MB | {0:N2} | {1:N2} | {2:+0.00;-0.00;0.00} |" -f $baselineRun.snipping_residency.working_set_mb, $upgradedRun.snipping_residency.working_set_mb, ($upgradedRun.snipping_residency.working_set_mb - $baselineRun.snipping_residency.working_set_mb)))
    [void]$md.AppendLine(("| Active Avg CPU (%) | {0:N2}% | {1:N2}% | {2:+0.00;-0.00;0.00}% |" -f $bAct.AvgCpuPct, $uAct.AvgCpuPct, ($uAct.AvgCpuPct - $bAct.AvgCpuPct)))
    [void]$md.AppendLine(("| Active Peak CPU (%) | {0:N2}% | {1:N2}% | {2:+0.00;-0.00;0.00}% |" -f $bAct.PeakCpuPct, $uAct.PeakCpuPct, ($uAct.PeakCpuPct - $bAct.PeakCpuPct)))
    [void]$md.AppendLine(("| Active Peak Working Set (MB) | {0:N2} | {1:N2} | {2:+0.00;-0.00;0.00} |" -f $bAct.PeakWorkingSetMb, $uAct.PeakWorkingSetMb, ($uAct.PeakWorkingSetMb - $bAct.PeakWorkingSetMb)))
    [void]$md.AppendLine(("| Active Peak Private Bytes (MB) | {0:N2} | {1:N2} | {2:+0.00;-0.00;0.00} |" -f $bAct.PeakPrivateMb, $uAct.PeakPrivateMb, ($uAct.PeakPrivateMb - $bAct.PeakPrivateMb)))
    [void]$md.AppendLine(("| Active GDI Handle Delta | {0} | {1} | {2:+0;-0;0} |" -f $bAct.GdiDelta, $uAct.GdiDelta, ($uAct.GdiDelta - $bAct.GdiDelta)))
    [void]$md.AppendLine(("| Active DWM Frames Dropped | {0} | {1} | {2:+0;-0;0} |" -f $bDwm.frames_dropped, $uDwm.frames_dropped, ($uDwm.frames_dropped - $bDwm.frames_dropped)))
    [void]$md.AppendLine()
    [void]$md.AppendLine('## 2. Upgraded Control Center Wi-Fi Sub-Panel Leg')
    [void]$md.AppendLine()
    [void]$md.AppendLine(("- Avg CPU: {0:N2}% | Peak CPU: {1:N2}% | Peak WS: {2:N2} MB | Peak Private: {3:N2} MB | GDI Delta: {4} | DWM Dropped: {5}" -f `
        $uWifi.AvgCpuPct, $uWifi.PeakCpuPct, $uWifi.PeakWorkingSetMb, $uWifi.PeakPrivateMb, $uWifi.GdiDelta, $upgradedRun.wifi_subpanel.dwm.frames_dropped))
    [void]$md.AppendLine()
    [void]$md.AppendLine('## 3. Upgraded Per-Surface GPU Frame Timings (`--bench`, 120 frames/surface)')
    [void]$md.AppendLine()
    [void]$md.AppendLine('| Surface | Backend | Mean (ms) | p50 (ms) | p95 (ms) | Max (ms) | GPU Textures |')
    [void]$md.AppendLine('| :--- | :--- | ---: | ---: | ---: | ---: | ---: |')
    foreach ($row in $benchJson) {
        [void]$md.AppendLine(("| {0} | ``{1}`` | {2:N3} | {3:N3} | {4:N3} | {5:N3} | {6} |" -f `
            $row.surface, $row.backend, $row.mean_ms, $row.p50_ms, $row.p95_ms, $row.max_ms, $row.gpu_textures))
    }

    $mdPath = Join-Path $OutDir 'bench_report.md'
    $md.ToString() | Set-Content -Path $mdPath -Encoding UTF8

    Write-Host "[bench] Completed. JSON: $jsonPath"
    Write-Host "[bench] Markdown: $mdPath"
} finally {
    if (-not $KeepBaselineWorktree -and (Test-Path $baselineWorktree)) {
        Write-Host "[bench] Removing baseline worktree $baselineWorktree..."
        git -C $RepoRoot worktree remove --force $baselineWorktree 2>$null | Out-Null
        if (Test-Path $baselineWorktree) {
            Remove-Item -Path $baselineWorktree -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
}
