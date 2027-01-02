<#
.SYNOPSIS
  4-Phase High-Load Stress & Resource Leak Test Suite for MacDock Suite inside Win11 VM.
  Measures WorkingSetMB, PrivateMB, HandleCount, GDI Objects, USER Objects, and CPU time
  across sustained churn to catch crashes, stalls, and GDI/USER/Handle/Memory leaks.
#>
[CmdletBinding()]
param(
    [string]$DistDir = "\\host.lan\Data\dist",
    [string]$ReportDir = "\\host.lan\Data\results",
    [switch]$ForceRunOnThisMachine
)

$ErrorActionPreference = "Continue"

# Safety guard
$currentUser = $env:USERNAME
$isSandbox = ($currentUser -eq "WDAGUtilityAccount") -or ($env:COMPUTERNAME -match '^[0-9a-fA-F]{8}-')
$isDockurVm = ($currentUser -eq "Docker") -and (Test-Path -LiteralPath "\\host.lan\Data")
if (-not $isSandbox -and -not $isDockurVm -and -not $ForceRunOnThisMachine) {
    Write-Host "[SAFETY BLOCK] Refusing to run stress test on physical host." -ForegroundColor Red
    exit 99
}

Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public static class Win32StressProbe {
    [DllImport("user32.dll")]
    public static extern uint GetGuiResources(IntPtr hProcess, uint uiFlags);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    public static extern IntPtr FindWindow(string lpClassName, string lpWindowName);
    [DllImport("user32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    public static extern bool IsWindowVisible(IntPtr hWnd);
}
"@ -ErrorAction SilentlyContinue

Add-Type -AssemblyName System.Drawing -ErrorAction SilentlyContinue
Add-Type -AssemblyName System.Windows.Forms -ErrorAction SilentlyContinue

function Get-ProcMetrics {
    param([int]$ProcessId)
    try {
        $p = Get-Process -Id $ProcessId -ErrorAction Stop
        $p.Refresh()
        $gdi  = [Win32StressProbe]::GetGuiResources($p.Handle, 0)
        $user = [Win32StressProbe]::GetGuiResources($p.Handle, 1)
        return [pscustomobject]@{
            Alive     = $true
            Pid       = $ProcessId
            WsMB      = [math]::Round($p.WorkingSet64 / 1MB, 1)
            PrivMB    = [math]::Round($p.PrivateMemorySize64 / 1MB, 1)
            Handles   = $p.HandleCount
            Gdi       = [int]$gdi
            User      = [int]$user
            CpuSec    = [math]::Round($p.TotalProcessorTime.TotalSeconds, 2)
            Threads   = $p.Threads.Count
        }
    } catch {
        return [pscustomobject]@{
            Alive = $false; Pid = $ProcessId; WsMB = 0; PrivMB = 0; Handles = 0; Gdi = 0; User = 0; CpuSec = 0; Threads = 0
        }
    }
}

function Stop-SuiteProcesses {
    foreach ($n in @("MacDock", "MacExplorer", "MacTaskMgr", "macdock-ifeo-shim", "notepad")) {
        Get-Process -Name $n -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
    }
    Start-Sleep -Milliseconds 400
}

$Checks = New-Object System.Collections.Generic.List[object]
$Samples = New-Object System.Collections.Generic.List[object]
$StartTs = Get-Date

function Add-Check([string]$Phase, [string]$Name, [bool]$Pass, [string]$Detail) {
    $st = if ($Pass) { "PASS" } else { "FAIL" }
    Write-Host ("[{0}] {1} :: {2} -> {3}" -f $st, $Phase, $Name, $Detail)
    $Checks.Add([pscustomobject]@{ Phase = $Phase; Name = $Name; Status = $st; Detail = $Detail })
}

function Add-Sample([string]$Phase, [string]$Label, [string]$App, $M) {
    $Samples.Add([pscustomobject]@{
        Phase = $Phase; Label = $Label; App = $App; Alive = $M.Alive
        WsMB = $M.WsMB; PrivMB = $M.PrivMB; Handles = $M.Handles; Gdi = $M.Gdi; User = $M.User; CpuSec = $M.CpuSec; Threads = $M.Threads
    })
}

Write-Host "=== Preparing Clean Install for Stress Suite ==="
Stop-SuiteProcesses
$LocalSetup = Join-Path $env:TEMP "MacDock-Setup-Stress.exe"
$SetupSrc = Get-ChildItem -LiteralPath $DistDir -Filter "MacDock-Setup-v*.exe" -ErrorAction Stop | Sort-Object LastWriteTime -Descending | Select-Object -First 1
$SetupSrcPath = if ($SetupSrc) { $SetupSrc.FullName } else { Join-Path $DistDir "MacDock-Setup-v1.0.0-beta.1.exe" }
Copy-Item -LiteralPath $SetupSrcPath -Destination $LocalSetup -Force -ErrorAction Stop
$InstallDir = Join-Path $env:LOCALAPPDATA "Programs\MacDock"
$instExe = Join-Path $InstallDir "MacDock.exe"
$instExp = Join-Path $InstallDir "MacExplorer.exe"
$instTm  = Join-Path $InstallDir "MacTaskMgr.exe"
$instUni = Join-Path $InstallDir "Uninstall.exe"

$instProc = Start-Process -FilePath $LocalSetup -ArgumentList @("--install", "--silent", "--no-launch") -Wait -PassThru
if ($instProc.ExitCode -ne 0 -or -not (Test-Path -LiteralPath $instExe)) {
    Write-Host "[FATAL] Install failed before stress test! (exit=$($instProc.ExitCode))" -ForegroundColor Red
    exit 1
}

# Clear boot_guard.json so clean stress starts are never affected
$appData = Join-Path $env:APPDATA "WinBarA"
if (Test-Path -LiteralPath (Join-Path $appData "boot_guard.json")) { Remove-Item -LiteralPath (Join-Path $appData "boot_guard.json") -Force }

# ============================================================================
# PHASE 1: MacDock 72-Window Churn & GDI/USER/Handle/Memory Leak Soak
# ============================================================================
Write-Host "`n=== PHASE 1: MacDock 72-Window Churn Soak ==="
$pDock = Start-Process -FilePath $instExe -PassThru
Start-Sleep -Seconds 5
$mBase = Get-ProcMetrics $pDock.Id
Add-Sample "P1-DockChurn" "t0_baseline" "MacDock" $mBase

$peakWs = $mBase.WsMB; $peakPriv = $mBase.PrivMB; $peakGdi = $mBase.Gdi; $peakUser = $mBase.User; $peakHdl = $mBase.Handles

# Spawn 6 waves x 12 real GUI windows (cmd windows with visible titles so Shell/Dock tracks every single one)
for ($wave = 1; $wave -le 6; $wave++) {
    $waveProcs = @()
    for ($w = 1; $w -le 12; $w++) {
        $waveProcs += Start-Process -FilePath "cmd.exe" -ArgumentList @("/c", "title MacDockStress_W${wave}_${w} & ping 127.0.0.1 -n 6 >nul") -PassThru
    }
    Start-Sleep -Seconds 3
    $mMid = Get-ProcMetrics $pDock.Id
    Add-Sample "P1-DockChurn" "wave${wave}_peak" "MacDock" $mMid
    if ($mMid.WsMB -gt $peakWs) { $peakWs = $mMid.WsMB }
    if ($mMid.PrivMB -gt $peakPriv) { $peakPriv = $mMid.PrivMB }
    if ($mMid.Gdi -gt $peakGdi) { $peakGdi = $mMid.Gdi }
    if ($mMid.User -gt $peakUser) { $peakUser = $mMid.User }
    if ($mMid.Handles -gt $peakHdl) { $peakHdl = $mMid.Handles }

    foreach ($wp in $waveProcs) {
        if (-not $wp.HasExited) { Stop-Process -Id $wp.Id -Force -ErrorAction SilentlyContinue }
    }
    Start-Sleep -Seconds 2
}

Start-Sleep -Seconds 5
$mEnd = Get-ProcMetrics $pDock.Id
Add-Sample "P1-DockChurn" "tEnd_cooldown" "MacDock" $mEnd

$dPriv = [math]::Round($mEnd.PrivMB - $mBase.PrivMB, 1)
$dGdi  = $mEnd.Gdi - $mBase.Gdi
$dUser = $mEnd.User - $mBase.User
$dHdl  = $mEnd.Handles - $mBase.Handles
$dCpu  = [math]::Round($mEnd.CpuSec - $mBase.CpuSec, 2)

Add-Check "P1-DockChurn" "MacDock survives 72-window churn without crash" $mEnd.Alive "baseWS=$($mBase.WsMB)MB peakWS=${peakWs}MB endWS=$($mEnd.WsMB)MB cpuDelta=${dCpu}s"
Add-Check "P1-DockChurn" "No GDI/USER object leak after cooldown (delta <= 80)" ($mEnd.Alive -and $dGdi -le 80 -and $dUser -le 80) "GDI: $($mBase.Gdi)->$($mEnd.Gdi) (peak=$peakGdi, d=$dGdi) | USER: $($mBase.User)->$($mEnd.User) (peak=$peakUser, d=$dUser)"
Add-Check "P1-DockChurn" "No Handle/PrivateMem leak after cooldown (dHdl<=150, dPriv<=60MB)" ($mEnd.Alive -and $dHdl -le 150 -and $dPriv -le 60) "Handles: $($mBase.Handles)->$($mEnd.Handles) (d=$dHdl) | PrivMB: $($mBase.PrivMB)->$($mEnd.PrivMB) (d=$dPriv)"

Start-Process -FilePath $instExe -ArgumentList @("--restore", "--no-elevate") -Wait
Start-Sleep -Seconds 1

# ============================================================================
# PHASE 2: MacExplorer 10,000-File Dir + 200 Real PNGs + 25x Rapid IPC Storm
# ============================================================================
Write-Host "`n=== PHASE 2: MacExplorer 10,000 Files + 200 PNGs + 25x IPC Storm ==="
$StressRoot = "C:\MacDockStressData"
$TenKDir    = Join-Path $StressRoot "TenKDir"
$ImgDir     = Join-Path $StressRoot "Images200"
$RecDir     = Join-Path $StressRoot "ToRecycle"
if (Test-Path -LiteralPath $StressRoot) { Remove-Item -LiteralPath $StressRoot -Recurse -Force -ErrorAction SilentlyContinue }
New-Item -ItemType Directory -Path $TenKDir, $ImgDir, $RecDir -Force | Out-Null

$genSw = [System.Diagnostics.Stopwatch]::StartNew()
$payload = [System.Text.Encoding]::ASCII.GetBytes("MacDock 10k stress payload")
for ($i = 1; $i -le 10000; $i++) {
    [System.IO.File]::WriteAllBytes((Join-Path $TenKDir ("item_{0:D5}.txt" -f $i)), $payload)
}
# Generate 200 real 64x64 PNG images for thumbnail/icon pipeline stress
$bmpTmp = New-Object System.Drawing.Bitmap(64, 64)
$gfxTmp = [System.Drawing.Graphics]::FromImage($bmpTmp)
for ($i = 1; $i -le 200; $i++) {
    $c = [System.Drawing.Color]::FromArgb(255, ($i * 7) % 255, ($i * 13) % 255, ($i * 29) % 255)
    $gfxTmp.Clear($c)
    $bmpTmp.Save((Join-Path $ImgDir ("img_{0:D3}.png" -f $i)), [System.Drawing.Imaging.ImageFormat]::Png)
}
$gfxTmp.Dispose(); $bmpTmp.Dispose()

# Generate & recycle 50 real files into Windows Recycle Bin
Add-Type -AssemblyName Microsoft.VisualBasic
for ($i = 1; $i -le 50; $i++) {
    $rf = Join-Path $RecDir ("recycled_{0:D3}.txt" -f $i)
    [System.IO.File]::WriteAllBytes($rf, $payload)
    [Microsoft.VisualBasic.FileIO.FileSystem]::DeleteFile($rf, 'OnlyErrorDialogs', 'SendToRecycleBin')
}
$genSw.Stop()
Write-Host ("Generated 10,000 files + 200 PNGs + 50 recycled items in {0}s" -f [math]::Round($genSw.Elapsed.TotalSeconds, 1))

$pExp = Start-Process -FilePath $instExp -ArgumentList @("`"$TenKDir`"") -PassThru
Start-Sleep -Seconds 5
$mExp0 = Get-ProcMetrics $pExp.Id
Add-Sample "P2-Explorer10K" "t0_10k_loaded" "MacExplorer" $mExp0

# Fire 25 rapid IPC tab launches!
$targets = @(
    "`"$ImgDir`"",
    "--recycle-bin",
    "`"$TenKDir`"",
    "`"C:\Windows\System32`"",
    "`"$InstallDir`""
)
$ipcFailed = 0
for ($k = 0; $k -lt 25; $k++) {
    $arg = $targets[$k % $targets.Count]
    $pCli = Start-Process -FilePath $instExp -ArgumentList @("--new-tab", $arg) -PassThru
    $done = $pCli.WaitForExit(5000)
    if (-not $done) { $ipcFailed++; Stop-Process -Id $pCli.Id -Force -ErrorAction SilentlyContinue }
    Start-Sleep -Milliseconds 350
    if ($k -eq 12) {
        Add-Sample "P2-Explorer10K" "mid_ipc12" "MacExplorer" (Get-ProcMetrics $pExp.Id)
    }
}
Start-Sleep -Seconds 4
$expProcs = @(Get-Process -Name "MacExplorer" -ErrorAction SilentlyContinue)
$mExpEnd = Get-ProcMetrics $pExp.Id
Add-Sample "P2-Explorer10K" "tEnd_after25ipc" "MacExplorer" $mExpEnd

$dExpPriv = [math]::Round($mExpEnd.PrivMB - $mExp0.PrivMB, 1)
$dExpGdi  = $mExpEnd.Gdi - $mExp0.Gdi
$dExpUser = $mExpEnd.User - $mExp0.User
$dExpHdl  = $mExpEnd.Handles - $mExp0.Handles

Add-Check "P2-Explorer10K" "10,000-file dir + 200 PNGs + 50 RecycleBin + 25x rapid IPC stays single-instance & alive" ($mExpEnd.Alive -and $expProcs.Count -eq 1 -and $ipcFailed -eq 0) "alive=$($mExpEnd.Alive) count=$($expProcs.Count) ipcTimeouts=$ipcFailed WS=$($mExpEnd.WsMB)MB Priv=$($mExpEnd.PrivMB)MB"
Add-Check "P2-Explorer10K" "Bounded resource growth under 25-tab storm (WS<400MB, GDI<600, USER<300)" ($mExpEnd.Alive -and $mExpEnd.WsMB -lt 400 -and $mExpEnd.Gdi -lt 600 -and $mExpEnd.User -lt 300) "WS: $($mExp0.WsMB)->$($mExpEnd.WsMB)MB | Priv: $($mExp0.PrivMB)->$($mExpEnd.PrivMB)MB (d=$dExpPriv) | GDI: $($mExp0.Gdi)->$($mExpEnd.Gdi) (d=$dExpGdi) | USER: $($mExp0.User)->$($mExpEnd.User) (d=$dExpUser) | Hdl: $($mExp0.Handles)->$($mExpEnd.Handles) (d=$dExpHdl)"

Stop-SuiteProcesses

# ============================================================================
# PHASE 3: MacTaskMgr 120-Process Storm & Memory Spike Stress
# ============================================================================
Write-Host "`n=== PHASE 3: MacTaskMgr 120-Process Storm ==="
$pTm = Start-Process -FilePath $instTm -PassThru
Start-Sleep -Seconds 4
$mTm0 = Get-ProcMetrics $pTm.Id
Add-Sample "P3-TaskMgrStorm" "t0_baseline" "MacTaskMgr" $mTm0

for ($wave = 1; $wave -le 4; $wave++) {
    $burst = @()
    for ($b = 1; $b -le 30; $b++) {
        $burst += Start-Process -FilePath "cmd.exe" -ArgumentList @("/c", "exit 0") -WindowStyle Hidden -PassThru
    }
    # Temporary 150 MB managed allocation spike to churn global memory telemetry
    $spike = New-Object byte[] (150MB)
    $spike[0] = 1; $spike[$spike.Length - 1] = 1
    Start-Sleep -Seconds 2
    Add-Sample "P3-TaskMgrStorm" "wave${wave}" "MacTaskMgr" (Get-ProcMetrics $pTm.Id)
    $spike = $null
    [System.GC]::Collect()
    foreach ($bp in $burst) { if (-not $bp.HasExited) { [void]$bp.WaitForExit(2000) } }
    Start-Sleep -Seconds 1
}

Start-Sleep -Seconds 4
$mTmEnd = Get-ProcMetrics $pTm.Id
Add-Sample "P3-TaskMgrStorm" "tEnd_cooldown" "MacTaskMgr" $mTmEnd

$dTmPriv = [math]::Round($mTmEnd.PrivMB - $mTm0.PrivMB, 1)
$dTmGdi  = $mTmEnd.Gdi - $mTm0.Gdi
$dTmUser = $mTmEnd.User - $mTm0.User
$dTmHdl  = $mTmEnd.Handles - $mTm0.Handles
$dTmCpu  = [math]::Round($mTmEnd.CpuSec - $mTm0.CpuSec, 2)

Add-Check "P3-TaskMgrStorm" "MacTaskMgr survives 120-process storm + 150MB spikes without crash" ($mTmEnd.Alive -and $mTmEnd.WsMB -lt 200) "WS: $($mTm0.WsMB)->$($mTmEnd.WsMB)MB | Priv: $($mTm0.PrivMB)->$($mTmEnd.PrivMB)MB | cpuDelta=${dTmCpu}s"
Add-Check "P3-TaskMgrStorm" "Zero Handle/GDI/USER leak in MacTaskMgr (dHdl<=100, dGdi<=50, dUser<=50)" ($mTmEnd.Alive -and $dTmHdl -le 100 -and $dTmGdi -le 50 -and $dTmUser -le 50) "Hdl: $($mTm0.Handles)->$($mTmEnd.Handles) (d=$dTmHdl) | GDI: $($mTm0.Gdi)->$($mTmEnd.Gdi) (d=$dTmGdi) | USER: $($mTm0.User)->$($mTmEnd.User) (d=$dTmUser)"

Stop-SuiteProcesses

# ============================================================================
# PHASE 4: Full 3-App Concurrent Peak Load Soak (30s)
# ============================================================================
Write-Host "`n=== PHASE 4: Full 3-App Concurrent Peak Load (30s) ==="
$pD4 = Start-Process -FilePath $instExe -PassThru
Start-Sleep -Seconds 3
$pE4 = Start-Process -FilePath $instExp -ArgumentList @("`"$TenKDir`"") -PassThru
$pT4 = Start-Process -FilePath $instTm -PassThru
Start-Sleep -Seconds 3

$peakComboWs = 0.0
for ($tick = 1; $tick -le 6; $tick++) {
    # Concurrent churn: 4 GUI windows + 10 short-lived processes + 2 IPC tab switches per 5s tick
    $gWins = @()
    for ($g = 1; $g -le 4; $g++) {
        $gWins += Start-Process -FilePath "cmd.exe" -ArgumentList @("/c", "title ComboStress_${tick}_${g} & ping 127.0.0.1 -n 4 >nul") -PassThru
    }
    for ($s = 1; $s -le 10; $s++) {
        Start-Process -FilePath "cmd.exe" -ArgumentList @("/c", "exit 0") -WindowStyle Hidden | Out-Null
    }
    $ipcTarget = if ($tick % 2 -eq 0) { "`"$ImgDir`"" } else { "--recycle-bin" }
    Start-Process -FilePath $instExp -ArgumentList @("--new-tab", $ipcTarget) -Wait
    Start-Sleep -Seconds 3

    $md = Get-ProcMetrics $pD4.Id
    $me = Get-ProcMetrics $pE4.Id
    $mt = Get-ProcMetrics $pT4.Id
    Add-Sample "P4-Combo" "tick${tick}" "MacDock" $md
    Add-Sample "P4-Combo" "tick${tick}" "MacExplorer" $me
    Add-Sample "P4-Combo" "tick${tick}" "MacTaskMgr" $mt
    $comboWs = [math]::Round($md.WsMB + $me.WsMB + $mt.WsMB, 1)
    if ($comboWs -gt $peakComboWs) { $peakComboWs = $comboWs }

    foreach ($gw in $gWins) { if (-not $gw.HasExited) { Stop-Process -Id $gw.Id -Force -ErrorAction SilentlyContinue } }
    Start-Sleep -Seconds 2
}

$mdF = Get-ProcMetrics $pD4.Id
$meF = Get-ProcMetrics $pE4.Id
$mtF = Get-ProcMetrics $pT4.Id
$allAlive4 = $mdF.Alive -and $meF.Alive -and $mtF.Alive
Add-Check "P4-Combo" "All 3 apps survive 30s concurrent window/process/IPC storm" ($allAlive4 -and $peakComboWs -lt 600) "Dock=$($mdF.WsMB)MB Exp=$($meF.WsMB)MB TaskMgr=$($mtF.WsMB)MB PeakTotal=${peakComboWs}MB"

# Cleanup & restore pristine VM state
Stop-SuiteProcesses
$uniProc = Start-Process -FilePath $instUni -ArgumentList @("--uninstall", "--silent") -Wait -PassThru
Start-Sleep -Seconds 4
Remove-Item -LiteralPath $StressRoot -Recurse -Force -ErrorAction SilentlyContinue
Clear-RecycleBin -Force -ErrorAction SilentlyContinue
$tbFinal = [Win32StressProbe]::IsWindowVisible([Win32StressProbe]::FindWindow("Shell_TrayWnd", $null))
Add-Check "P4-Cleanup" "Post-stress silent uninstall restores native taskbar cleanly" ($uniProc.ExitCode -eq 0 -and $tbFinal -eq $true) "exit=$($uniProc.ExitCode) taskbarVisible=$tbFinal"

# ============================================================================
# Write Stress & Leak Report (UTF-8 without BOM)
# ============================================================================
$EndTs = Get-Date
$DurS = [math]::Round(($EndTs - $StartTs).TotalSeconds, 1)
$PassN = @($Checks | Where-Object { $_.Status -eq "PASS" }).Count
$FailN = @($Checks | Where-Object { $_.Status -eq "FAIL" }).Count

$sb = New-Object System.Text.StringBuilder
[void]$sb.AppendLine("# MacDock Win11 High-Load Stress & Leak Test Report")
[void]$sb.AppendLine("")
[void]$sb.AppendLine("- **Timestamp**: $($EndTs.ToString('yyyy-MM-dd HH:mm:ss'))")
[void]$sb.AppendLine("- **Duration**: ${DurS}s")
[void]$sb.AppendLine("- **Summary**: **$PassN / $($Checks.Count) PASSED**, **$FailN FAILED**")
[void]$sb.AppendLine("")
[void]$sb.AppendLine("## Stress Verdict Table")
[void]$sb.AppendLine("")
[void]$sb.AppendLine("| Phase | Check | Status | Detail |")
[void]$sb.AppendLine("|---|---|---|---|")
foreach ($c in $Checks) {
    $d = ($c.Detail -replace '\|', '/' -replace '\r?\n', ' ')
    [void]$sb.AppendLine("| $($c.Phase) | $($c.Name) | **$($c.Status)** | $d |")
}
[void]$sb.AppendLine("")
[void]$sb.AppendLine("## Time-Series Resource Telemetry (WS / Private / Handles / GDI / USER / CPU)")
[void]$sb.AppendLine("")
[void]$sb.AppendLine("| Phase | Sample | App | Alive | WS (MB) | Private (MB) | Handles | GDI | USER | CPU (s) | Threads |")
[void]$sb.AppendLine("|---|---|---|---|---:|---:|---:|---:|---:|---:|---:|")
foreach ($s in $Samples) {
    [void]$sb.AppendLine("| $($s.Phase) | $($s.Label) | $($s.App) | $($s.Alive) | $($s.WsMB) | $($s.PrivMB) | $($s.Handles) | $($s.Gdi) | $($s.User) | $($s.CpuSec) | $($s.Threads) |")
}

if (-not (Test-Path -LiteralPath $ReportDir)) {
    New-Item -ItemType Directory -Path $ReportDir -Force | Out-Null
}
$outPath = Join-Path $ReportDir "stress-test-report.md"
[System.IO.File]::WriteAllText($outPath, $sb.ToString(), (New-Object System.Text.UTF8Encoding($false)))
Write-Host "`nDONE: $PassN / $($Checks.Count) PASSED, $FailN FAILED (${DurS}s) -> $outPath"
if ($FailN -gt 0) { exit 1 } else { exit 0 }
