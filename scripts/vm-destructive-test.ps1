<#
.SYNOPSIS
  Automated Hostile / Destructive Test Suite for MacDock (Win11 VM / Windows Sandbox).
  Compatible with Windows PowerShell 5.1 (built into Windows Sandbox) and PowerShell 7+.

.DESCRIPTION
  Runs 12 destructive test suites against MacDock binaries, installer/uninstaller,
  HKCU Explorer L2 takeover, HKLM IFEO takeover, BootGuard crash-loop watchdog,
  explorer.exe restart chaos, Nilesoft preset sync, and full offline/online recovery.

  SAFETY GUARD: Refuses to run on a physical host unless running inside Windows Sandbox
  (user WDAGUtilityAccount) or explicitly invoked with -ForceRunOnThisMachine.
#>
[CmdletBinding()]
param(
    [string]$DistDir = "C:\Users\WDAGUtilityAccount\Desktop\MacDock-Dist",
    [string]$ReportDir = "C:\Users\WDAGUtilityAccount\Desktop\MacDock-Results",
    [switch]$ForceRunOnThisMachine
)

$ErrorActionPreference = "Continue"

# --- Safety Guard: NEVER accidentally execute destructive tests on physical host ---
$currentUser = $env:USERNAME
$isSandbox = ($currentUser -eq "WDAGUtilityAccount") -or ($env:COMPUTERNAME -match '^[0-9a-fA-F]{8}-')
$isDockurVm = ($currentUser -eq "Docker") -and (Test-Path -LiteralPath "\\host.lan\Data")
if (-not $isSandbox -and -not $isDockurVm -and -not $ForceRunOnThisMachine) {
    Write-Host "[SAFETY BLOCK] Refusing to run destructive test suite on physical host (User=$currentUser, Host=$env:COMPUTERNAME)." -ForegroundColor Red
    Write-Host "Run inside Windows Sandbox / dockurr Win11 VM or pass -ForceRunOnThisMachine inside a dedicated VM." -ForegroundColor Yellow
    exit 99
}

$isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
    [Security.Principal.WindowsBuiltInRole]::Administrator
)

# Unicode helper for Chinese filenames (keeps script 100% pure ASCII for PS 5.1 safety)
$FN_RESTORE_CMD = ([string][char]0x6062 + [char]0x590D + [char]0x539F + [char]0x751F + [char]0x4EFB + [char]0x52A1 + [char]0x680F + ".cmd")
$FN_IFEO_REG    = ([string][char]0x6062 + [char]0x590D + [char]0x539F + [char]0x751F + [char]0x4EFB + [char]0x52A1 + [char]0x7BA1 + [char]0x7406 + [char]0x5668 + "_IFEO.reg")
$FN_GUIDE_MD    = ([string][char]0x4F7F + [char]0x7528 + [char]0x8BF4 + [char]0x660E + ".md")

# Win32 helper for taskbar visibility check
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public static class Win32TaskbarProbe {
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    public static extern IntPtr FindWindow(string lpClassName, string lpWindowName);
    [DllImport("user32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    public static extern bool IsWindowVisible(IntPtr hWnd);
}
"@ -ErrorAction SilentlyContinue

function Get-TaskbarVisible {
    $hwnd = [Win32TaskbarProbe]::FindWindow("Shell_TrayWnd", $null)
    if ($hwnd -eq [IntPtr]::Zero) { return $null }
    return [Win32TaskbarProbe]::IsWindowVisible($hwnd)
}

function Get-RegValueSafe {
    param(
        [ValidateSet("HKLM","HKCU")][string]$Hive,
        [ValidateSet("View64","View32")][string]$View,
        [string]$SubKey,
        [string]$ValueName
    )
    try {
        $regHive = if ($Hive -eq "HKLM") { [Microsoft.Win32.RegistryHive]::LocalMachine } else { [Microsoft.Win32.RegistryHive]::CurrentUser }
        $regView = if ($View -eq "View64") { [Microsoft.Win32.RegistryView]::Registry64 } else { [Microsoft.Win32.RegistryView]::Registry32 }
        $base = [Microsoft.Win32.RegistryKey]::OpenBaseKey($regHive, $regView)
        $key = $base.OpenSubKey($SubKey, $false)
        if ($null -eq $key) { $base.Dispose(); return "<ABSENT>" }
        $val = $key.GetValue($ValueName, $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        $key.Dispose()
        $base.Dispose()
        if ($null -eq $val) { return "<ABSENT>" }
        return [string]$val
    } catch {
        return "<ERROR:$($_.Exception.Message)>"
    }
}

function Set-RegSzSafe {
    param(
        [ValidateSet("HKLM","HKCU")][string]$Hive,
        [ValidateSet("View64","View32")][string]$View,
        [string]$SubKey,
        [string]$ValueName,
        [string]$Value
    )
    $regHive = if ($Hive -eq "HKLM") { [Microsoft.Win32.RegistryHive]::LocalMachine } else { [Microsoft.Win32.RegistryHive]::CurrentUser }
    $regView = if ($View -eq "View64") { [Microsoft.Win32.RegistryView]::Registry64 } else { [Microsoft.Win32.RegistryView]::Registry32 }
    $base = [Microsoft.Win32.RegistryKey]::OpenBaseKey($regHive, $regView)
    $key = $base.CreateSubKey($SubKey, $true)
    $key.SetValue($ValueName, $Value, [Microsoft.Win32.RegistryValueKind]::String)
    $key.Dispose()
    $base.Dispose()
}

function Remove-RegValueSafe {
    param(
        [ValidateSet("HKLM","HKCU")][string]$Hive,
        [ValidateSet("View64","View32")][string]$View,
        [string]$SubKey,
        [string]$ValueName
    )
    try {
        $regHive = if ($Hive -eq "HKLM") { [Microsoft.Win32.RegistryHive]::LocalMachine } else { [Microsoft.Win32.RegistryHive]::CurrentUser }
        $regView = if ($View -eq "View64") { [Microsoft.Win32.RegistryView]::Registry64 } else { [Microsoft.Win32.RegistryView]::Registry32 }
        $base = [Microsoft.Win32.RegistryKey]::OpenBaseKey($regHive, $regView)
        $key = $base.OpenSubKey($SubKey, $true)
        if ($null -ne $key) {
            $key.DeleteValue($ValueName, $false)
            $key.Dispose()
        }
        $base.Dispose()
    } catch {}
}

function Invoke-ExeWait {
    param(
        [string]$FilePath,
        [string[]]$ArgumentList = @(),
        [int]$TimeoutSec = 30
    )
    if (-not (Test-Path -LiteralPath $FilePath)) {
        return [pscustomobject]@{ ExitCode = -404; StdOut = ""; StdErr = "FILE_NOT_FOUND: $FilePath"; TimedOut = $false }
    }
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $FilePath
    if ($ArgumentList.Count -gt 0) {
        $escaped = foreach ($a in $ArgumentList) {
            if ($null -eq $a -or $a.Length -eq 0) {
                '""'
            } elseif ($a -match '[\s"]') {
                # Windows CRT CommandLineToArgvW rules: double backslashes before '"' and before closing '"'.
                $q = [regex]::Replace($a, '(\\*)"', '$1$1\"')
                $q = [regex]::Replace($q, '(\\+)$', '$1$1')
                '"' + $q + '"'
            } else {
                $a
            }
        }
        $psi.Arguments = ($escaped -join ' ')
    }
    $psi.UseShellExecute = $false
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.CreateNoWindow = $true
    $proc = New-Object System.Diagnostics.Process
    $proc.StartInfo = $psi
    [void]$proc.Start()
    $stdoutTask = $proc.StandardOutput.ReadToEndAsync()
    $stderrTask = $proc.StandardError.ReadToEndAsync()
    $finished = $proc.WaitForExit($TimeoutSec * 1000)
    if (-not $finished) {
        try { $proc.Kill() } catch {}
        return [pscustomobject]@{ ExitCode = -999; StdOut = ""; StdErr = "TIMEOUT after ${TimeoutSec}s"; TimedOut = $true }
    }
    $stdout = $stdoutTask.GetAwaiter().GetResult()
    $stderr = $stderrTask.GetAwaiter().GetResult()
    return [pscustomobject]@{ ExitCode = $proc.ExitCode; StdOut = $stdout.Trim(); StdErr = $stderr.Trim(); TimedOut = $false }
}

function Stop-MacDockProcesses {
    foreach ($name in @("MacDock", "MacExplorer", "MacTaskMgr", "macdock-ifeo-shim", "Taskmgr")) {
        Get-Process -Name $name -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
    }
    Start-Sleep -Milliseconds 400
}

# --- Results Tracker ---
$Results = New-Object System.Collections.Generic.List[object]
$StartTime = Get-Date

function Record-Check {
    param(
        [string]$Suite,
        [string]$Case,
        [bool]$Passed,
        [string]$Detail = ""
    )
    $status = if ($Passed) { "PASS" } else { "FAIL" }
    $color  = if ($Passed) { "Green" } else { "Red" }
    Write-Host ("[{0}] {1} :: {2} {3}" -f $status, $Suite, $Case, $(if ($Detail) { "-> $Detail" } else { "" })) -ForegroundColor $color
    $Results.Add([pscustomobject]@{
        Suite  = $Suite
        Case   = $Case
        Status = $status
        Detail = $Detail
    })
}

# Prepare report folder & local writable scratch workspace (DistDir is ReadOnly in Sandbox)
if (-not (Test-Path -LiteralPath $ReportDir)) {
    New-Item -ItemType Directory -Path $ReportDir -Force | Out-Null
}
$WorkDir = Join-Path $env:TEMP "MacDock_DestructiveWork"
if (Test-Path -LiteralPath $WorkDir) { Remove-Item -LiteralPath $WorkDir -Recurse -Force -ErrorAction SilentlyContinue }
New-Item -ItemType Directory -Path $WorkDir -Force | Out-Null

Write-Host "============================================================" -ForegroundColor Cyan
Write-Host " MacDock Win11 Destructive Test Suite" -ForegroundColor Cyan
Write-Host " User=$currentUser | Admin=$isAdmin | OS=$([Environment]::OSVersion.VersionString)" -ForegroundColor Cyan
Write-Host " DistDir=$DistDir" -ForegroundColor Cyan
Write-Host " ReportDir=$ReportDir" -ForegroundColor Cyan
Write-Host "============================================================" -ForegroundColor Cyan

# Copy Dist payloads locally so portable mode & standalone tests can write data\
$LocalDist = Join-Path $WorkDir "dist"
if (-not (Test-Path -LiteralPath $DistDir -PathType Container)) {
    Write-Host "[FATAL] DistDir not found: $DistDir" -ForegroundColor Red
    exit 1
}
Copy-Item -LiteralPath $DistDir -Destination $LocalDist -Recurse -Force -ErrorAction Stop
$SetupItem      = Get-ChildItem -LiteralPath $LocalDist -Filter "MacDock-Setup-v*.exe" | Sort-Object LastWriteTime -Descending | Select-Object -First 1
$PortableItem   = Get-ChildItem -LiteralPath $LocalDist -Directory -Filter "MacDock-v*-portable" | Sort-Object LastWriteTime -Descending | Select-Object -First 1
$SetupExe       = if ($SetupItem) { $SetupItem.FullName } else { Join-Path $LocalDist "MacDock-Setup-v1.0.0-beta.1.exe" }
$PortableDir    = if ($PortableItem) { $PortableItem.FullName } else { Join-Path $LocalDist "MacDock-v1.0.0-beta.1-portable" }
$StandaloneExp  = Join-Path $LocalDist "MacExplorer\MacExplorer.exe"
$StandaloneTm   = Join-Path $LocalDist "MacTaskMgr\MacTaskMgr.exe"
$StandaloneShim = Join-Path $LocalDist "MacTaskMgr\macdock-ifeo-shim.exe"

$IFEO_SUBKEY = "SOFTWARE\Microsoft\Windows NT\CurrentVersion\Image File Execution Options\taskmgr.exe"
$EXP_DIR_KEY = "Software\Classes\Directory\shell\open\command"
$EXP_DRV_KEY = "Software\Classes\Drive\shell\open\command"
$EXP_BIN_KEY = "Software\Classes\CLSID\{645FF040-5081-101B-9F08-00AA002F954E}\shell\open\command"

function Test-ExplorerL2Clean {
    $d1 = Get-RegValueSafe HKCU View64 $EXP_DIR_KEY ""
    $d2 = Get-RegValueSafe HKCU View64 $EXP_DIR_KEY "DelegateExecute"
    $v1 = Get-RegValueSafe HKCU View64 $EXP_DRV_KEY ""
    $v2 = Get-RegValueSafe HKCU View64 $EXP_DRV_KEY "DelegateExecute"
    $b1 = Get-RegValueSafe HKCU View64 $EXP_BIN_KEY ""
    $b2 = Get-RegValueSafe HKCU View64 $EXP_BIN_KEY "DelegateExecute"
    return ($d1 -eq "<ABSENT>" -and $d2 -eq "<ABSENT>" -and $v1 -eq "<ABSENT>" -and $v2 -eq "<ABSENT>" -and $b1 -eq "<ABSENT>" -and $b2 -eq "<ABSENT>")
}

function Test-IfeoClean {
    $n64 = Get-RegValueSafe HKLM View64 $IFEO_SUBKEY "Debugger"
    $w32 = Get-RegValueSafe HKLM View32 $IFEO_SUBKEY "Debugger"
    return ($n64 -eq "<ABSENT>" -and $w32 -eq "<ABSENT>")
}

# ============================================================================
# SUITE 1: Environment, Baseline & Binary Smoke Tests
# ============================================================================
Record-Check "S01-Baseline" "Running as Administrator" $isAdmin "Required for HKLM IFEO & Program Files tests"
Record-Check "S01-Baseline" "Setup & portable artifacts present" ((Test-Path $SetupExe) -and (Test-Path $PortableDir) -and (Test-Path $StandaloneExp)) "Setup=$SetupExe"
$baseTaskbar = Get-TaskbarVisible
Record-Check "S01-Baseline" "Native Shell_TrayWnd baseline visible" ($baseTaskbar -eq $true) "Visible=$baseTaskbar"

foreach ($bin in @(
    (Join-Path $PortableDir "MacDock.exe"),
    (Join-Path $PortableDir "MacTaskMgr.exe"),
    (Join-Path $PortableDir "MacExplorer.exe"),
    (Join-Path $PortableDir "macdock-ifeo-shim.exe")
)) {
    $r = Invoke-ExeWait -FilePath $bin -ArgumentList @("--smoke-test")
    Record-Check "S01-Smoke" "$(Split-Path $bin -Leaf) --smoke-test" ($r.ExitCode -eq 0) "exit=$($r.ExitCode) err=$($r.StdErr)"
}

# ============================================================================
# SUITE 2: Installer Hostile Paths, Junction Trap & Clean Silent Install
# ============================================================================
$badDirs = @(
    "C:\",
    "C:\Windows\MacDockEvil",
    "C:\Program Files",
    $env:USERPROFILE,
    "\\127.0.0.1\c$\MacDockEvil",
    "C:\Temp\..\MacDockEvil"
)
foreach ($bd in $badDirs) {
    $r = Invoke-ExeWait -FilePath $SetupExe -ArgumentList @("--install", "--silent", "--no-launch", "--no-reg", "--dir", $bd)
    Record-Check "S02-InstallerSec" "Reject forbidden install dir: $bd" ($r.ExitCode -eq 1) "exit=$($r.ExitCode)"
}

# Junction trap test
$canaryTarget = Join-Path $WorkDir "CanaryTarget"
$canaryJunc   = Join-Path $WorkDir "CanaryJunction"
New-Item -ItemType Directory -Path $canaryTarget -Force | Out-Null
Set-Content -LiteralPath (Join-Path $canaryTarget "sentinel.txt") -Value "DO_NOT_TOUCH" -Encoding Ascii
New-Item -ItemType Junction -Path $canaryJunc -Target $canaryTarget | Out-Null
$rJunc = Invoke-ExeWait -FilePath $SetupExe -ArgumentList @("--install", "--silent", "--no-launch", "--no-reg", "--dir", $canaryJunc)
$sentinelIntact = (Test-Path -LiteralPath (Join-Path $canaryTarget "sentinel.txt")) -and -not (Test-Path -LiteralPath (Join-Path $canaryTarget "MacDock.exe"))
Record-Check "S02-InstallerSec" "Reject NTFS junction install dir" ($rJunc.ExitCode -eq 1 -and $sentinelIntact) "exit=$($rJunc.ExitCode) sentinelIntact=$sentinelIntact"

# Clean silent install to default %LOCALAPPDATA%\Programs\MacDock
$InstallDir = Join-Path $env:LOCALAPPDATA "Programs\MacDock"
$rInst = Invoke-ExeWait -FilePath $SetupExe -ArgumentList @("--install", "--silent", "--no-launch")
$instExe = Join-Path $InstallDir "MacDock.exe"
$instExp = Join-Path $InstallDir "MacExplorer.exe"
$instTm  = Join-Path $InstallDir "MacTaskMgr.exe"
$instShm = Join-Path $InstallDir "macdock-ifeo-shim.exe"
$instUni = Join-Path $InstallDir "Uninstall.exe"
$allFilesOk = (Test-Path $instExe) -and (Test-Path $instExp) -and (Test-Path $instTm) -and (Test-Path $instShm) -and (Test-Path $instUni) -and (Test-Path (Join-Path $InstallDir $FN_RESTORE_CMD)) -and (Test-Path (Join-Path $InstallDir $FN_IFEO_REG))
$runVal = Get-RegValueSafe HKCU View64 "Software\Microsoft\Windows\CurrentVersion\Run" "MacDock"
$uninstVal = Get-RegValueSafe HKCU View64 "Software\Microsoft\Windows\CurrentVersion\Uninstall\MacDock" "UninstallString"
Record-Check "S02-Install" "Clean silent install payloads & registry" ($rInst.ExitCode -eq 0 -and $allFilesOk -and $runVal -ne "<ABSENT>" -and $uninstVal -ne "<ABSENT>") "exit=$($rInst.ExitCode) files=$allFilesOk"

# ============================================================================
# SUITE 3: Live Launch, Single-Instance, Hard Kill & Taskbar Restore
# ============================================================================
$appDataDir = Join-Path $env:APPDATA "WinBarA"
if (Test-Path (Join-Path $appDataDir "boot_guard.json")) { Remove-Item (Join-Path $appDataDir "boot_guard.json") -Force }
$p1 = Start-Process -FilePath $instExe -PassThru
Start-Sleep -Seconds 4
$p1Alive = -not $p1.HasExited
$tbHidden = (Get-TaskbarVisible) -eq $false
$tbBackupExists = Test-Path (Join-Path $appDataDir "taskbar_state.txt")
Record-Check "S03-LiveKill" "MacDock launches & hides native taskbar" ($p1Alive -and $tbHidden) "alive=$p1Alive tbHidden=$tbHidden backup=$tbBackupExists"

# Duplicate launch mutex check
$p2 = Start-Process -FilePath $instExe -PassThru
$p2Exited = $p2.WaitForExit(5000)
$p1StillAlive = -not $p1.HasExited
Record-Check "S03-LiveKill" "Single-instance mutex rejects duplicate" ($p2Exited -and $p1StillAlive) "dupExited=$p2Exited p1Alive=$p1StillAlive"

# Hard kill (no graceful shutdown!)
Stop-Process -Id $p1.Id -Force -ErrorAction SilentlyContinue
Start-Sleep -Milliseconds 600
$rRes = Invoke-ExeWait -FilePath $instExe -ArgumentList @("--restore", "--no-elevate")
Start-Sleep -Milliseconds 600
$tbBack = (Get-TaskbarVisible) -eq $true
Record-Check "S03-LiveKill" "Hard kill -> --restore recovers taskbar" ($rRes.ExitCode -eq 0 -and $tbBack) "exit=$($rRes.ExitCode) visible=$tbBack err=$($rRes.StdErr)"

# ============================================================================
# SUITE 4: BootGuard Crash-Loop Watchdog (3x Rapid Kills in <60s)
# ============================================================================
if (Test-Path (Join-Path $appDataDir "boot_guard.json")) { Remove-Item (Join-Path $appDataDir "boot_guard.json") -Force }
for ($i = 1; $i -le 2; $i++) {
    $px = Start-Process -FilePath $instExe -PassThru
    Start-Sleep -Milliseconds 1200
    if (-not $px.HasExited) { Stop-Process -Id $px.Id -Force -ErrorAction SilentlyContinue }
    Start-Sleep -Milliseconds 300
}
# 3rd launch should immediately trigger CrashLoopRollback, restore taskbar, and exit on its own!
$p3 = Start-Process -FilePath $instExe -PassThru
$p3AutoExited = $p3.WaitForExit(6000)
Start-Sleep -Milliseconds 500
$tbAfterGuard = (Get-TaskbarVisible) -eq $true
if (-not $p3AutoExited) { Stop-Process -Id $p3.Id -Force -ErrorAction SilentlyContinue }
Record-Check "S04-BootGuard" "3rd rapid unclean start auto-rolls back & exits" ($p3AutoExited -and $tbAfterGuard) "autoExited=$p3AutoExited tbVisible=$tbAfterGuard"

# 4th launch should proceed normally (counter was reset after rollback)
$p4 = Start-Process -FilePath $instExe -PassThru
Start-Sleep -Seconds 3
$p4Alive = -not $p4.HasExited
$rQuit = Invoke-ExeWait -FilePath $instExe -ArgumentList @("--quit")
$p4Stopped = $p4.WaitForExit(5000)
Start-Sleep -Milliseconds 500
$tbAfterQuit = (Get-TaskbarVisible) -eq $true
if (-not $p4Stopped) { Stop-Process -Id $p4.Id -Force -ErrorAction SilentlyContinue }
Record-Check "S04-BootGuard" "Post-rollback 4th start runs & --quit restores cleanly" ($p4Alive -and $p4Stopped -and $tbAfterQuit) "alive=$p4Alive stopped=$p4Stopped tbVisible=$tbAfterQuit"

# ============================================================================
# SUITE 5: Explorer.exe Restart Chaos While MacDock Running
# ============================================================================
$pExp = Start-Process -FilePath $instExe -PassThru
Start-Sleep -Seconds 3
Get-Process -Name explorer -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
Start-Sleep -Seconds 2
if (-not (Get-Process -Name explorer -ErrorAction SilentlyContinue)) {
    Start-Process explorer.exe
}
Start-Sleep -Seconds 4
$survivedExplorer = -not $pExp.HasExited
$rRestExp = Invoke-ExeWait -FilePath $instExe -ArgumentList @("--restore", "--no-elevate")
Start-Sleep -Seconds 1
$tbAfterChaos = (Get-TaskbarVisible) -eq $true
Record-Check "S05-ExplorerChaos" "Survives explorer.exe kill+restart & restores taskbar" ($survivedExplorer -and $rRestExp.ExitCode -eq 0 -and $tbAfterChaos) "survived=$survivedExplorer restoreExit=$($rRestExp.ExitCode) tbVisible=$tbAfterChaos"

# ============================================================================
# SUITE 6: Explorer L2 Takeover, Portable Red-Line & Manifest Tampering
# ============================================================================
# 6a. Portable guard must block portable MacExplorer.exe
$portableExp = Join-Path $PortableDir "MacExplorer.exe"
$rPortBlock = Invoke-ExeWait -FilePath $instExe -ArgumentList @("--enable-explorer-l2", "--explorer-src=$portableExp")
Record-Check "S06-ExplorerL2" "Block portable.flag directory for Explorer L2" ($rPortBlock.ExitCode -eq 1 -and (Test-ExplorerL2Clean)) "exit=$($rPortBlock.ExitCode)"

# 6b. Wrong executable name / UNC / symlink rejection
$rBadName = Invoke-ExeWait -FilePath $instExe -ArgumentList @("--enable-explorer-l2", "--explorer-src=C:\Windows\System32\cmd.exe")
$rUncExp  = Invoke-ExeWait -FilePath $instExe -ArgumentList @("--enable-explorer-l2", "--explorer-src=\\127.0.0.1\c$\MacExplorer.exe")
Record-Check "S06-ExplorerL2" "Reject non-MacExplorer & UNC paths" ($rBadName.ExitCode -eq 1 -and $rUncExp.ExitCode -eq 1 -and (Test-ExplorerL2Clean)) "badName=$($rBadName.ExitCode) unc=$($rUncExp.ExitCode)"

# 6c. Pre-existing 3rd-party value preservation + full 6-value enable
Set-RegSzSafe HKCU View64 $EXP_DIR_KEY "" '"C:\ThirdParty\FM.exe" "%1"'
$rExpOn = Invoke-ExeWait -FilePath $instExe -ArgumentList @("--enable-explorer-l2", "--explorer-src=$instExp")
$stOn = Invoke-ExeWait -FilePath $instExe -ArgumentList @("--takeover-status")
$dirCmd = Get-RegValueSafe HKCU View64 $EXP_DIR_KEY ""
$dirDel = Get-RegValueSafe HKCU View64 $EXP_DIR_KEY "DelegateExecute"
$drvCmd = Get-RegValueSafe HKCU View64 $EXP_DRV_KEY ""
$drvDel = Get-RegValueSafe HKCU View64 $EXP_DRV_KEY "DelegateExecute"
$binCmd = Get-RegValueSafe HKCU View64 $EXP_BIN_KEY ""
$binDel = Get-RegValueSafe HKCU View64 $EXP_BIN_KEY "DelegateExecute"
$expAllSet = ($rExpOn.ExitCode -eq 0) -and ($dirCmd -match 'MacExplorer\.exe') -and ($dirDel -eq "") -and ($drvCmd -match 'MacExplorer\.exe') -and ($drvDel -eq "") -and ($binCmd -match '--recycle-bin') -and ($binDel -eq "")
Record-Check "S06-ExplorerL2" "Enable writes all 6 HKCU keys incl. RecycleBin & empty DelegateExecute" $expAllSet "exit=$($rExpOn.ExitCode) binCmd=$binCmd"

# 6d. Tamper restore_manifest.json with malicious HKLM/Winlogon entry (AND write with UTF-8 BOM via PS 5.1!)
#     -> must strip BOM, ignore tampered HKLM entry, & still restore exact pre-MacDock baseline!
$manifestPath = Join-Path $appDataDir "restore_manifest.json"
if (Test-Path $manifestPath) {
    $mObj = Get-Content -LiteralPath $manifestPath -Raw | ConvertFrom-Json
    $evilEntry = [pscustomobject]@{
        tag        = "explorer_l2"
        root       = "HKLM"
        view       = "64"
        subkey     = "SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon"
        value_name = "Shell"
        prev_type  = "sz"
        prev_val   = "evil.exe"
    }
    $mObj.entries = @($mObj.entries) + $evilEntry
    # Intentionally write UTF-8 WITH BOM via Set-Content -Encoding UTF8 to verify BOM resilience!
    $mObj | ConvertTo-Json -Depth 10 | Set-Content -LiteralPath $manifestPath -Encoding UTF8
}
$rExpOff = Invoke-ExeWait -FilePath $instExe -ArgumentList @("--disable-explorer-l2")
$restoredDir = Get-RegValueSafe HKCU View64 $EXP_DIR_KEY ""
$winlogonShell = Get-RegValueSafe HKLM View64 "SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon" "Shell"
$baselineOk = ($rExpOff.ExitCode -eq 0) -and ($restoredDir -eq '"C:\ThirdParty\FM.exe" "%1"') -and ($winlogonShell -ne "evil.exe")
Record-Check "S06-ExplorerL2" "Disable handles BOM + drops tampered HKLM entry & restores baseline" $baselineOk "restoredDir=$restoredDir winlogon=$winlogonShell"
Remove-RegValueSafe HKCU View64 $EXP_DIR_KEY ""

# 6e. Lost manifest defensive cleanup
$rExpOn2 = Invoke-ExeWait -FilePath $instExe -ArgumentList @("--enable-explorer-l2", "--explorer-src=$instExp")
if (Test-Path $manifestPath) { Remove-Item -LiteralPath $manifestPath -Force }
$rExpOff2 = Invoke-ExeWait -FilePath $instExe -ArgumentList @("--disable-explorer-l2")
Record-Check "S06-ExplorerL2" "Lost-manifest defensive cleanup removes all 6 keys" ($rExpOn2.ExitCode -eq 0 -and $rExpOff2.ExitCode -eq 0 -and (Test-ExplorerL2Clean)) "offExit=$($rExpOff2.ExitCode)"

# ============================================================================
# SUITE 7: Task Manager IFEO L2 (HKLM 64+32), Live Intercept, LPE & Offline .reg
# ============================================================================
# 7a. Reject invalid / UNC / wrong-name shim src
$rBadShim = Invoke-ExeWait -FilePath $instExe -ArgumentList @("--enable-ifeo", "--no-elevate", "--shim-src=C:\Windows\System32\cmd.exe", "--taskmgr-src=$instTm")
Record-Check "S07-IFEO" "Reject non-shim executable for --enable-ifeo" ($rBadShim.ExitCode -eq 1 -and (Test-IfeoClean)) "exit=$($rBadShim.ExitCode)"

# 7b. Live HKLM IFEO Enable -> deploys to C:\Program Files\MacDock\ & writes both views
$rIfeoOn = Invoke-ExeWait -FilePath $instExe -ArgumentList @("--enable-ifeo", "--no-elevate", "--shim-src=$instShm", "--taskmgr-src=$instTm")
$pfDir  = "C:\Program Files\MacDock"
$pfShim = Join-Path $pfDir "macdock-ifeo-shim.exe"
$pfTm   = Join-Path $pfDir "MacTaskMgr.exe"
$pfReg  = Join-Path $pfDir $FN_IFEO_REG
$v64 = Get-RegValueSafe HKLM View64 $IFEO_SUBKEY "Debugger"
$v32 = Get-RegValueSafe HKLM View32 $IFEO_SUBKEY "Debugger"
$ifeoDeployed = ($rIfeoOn.ExitCode -eq 0) -and (Test-Path $pfShim) -and (Test-Path $pfTm) -and (Test-Path $pfReg) -and ($v64 -match 'Program Files\\MacDock\\macdock-ifeo-shim\.exe') -and ($v32 -match 'Program Files\\MacDock\\macdock-ifeo-shim\.exe')
Record-Check "S07-IFEO" "Enable deploys to Program Files & writes Native64+Wow6432" $ifeoDeployed "exit=$($rIfeoOn.ExitCode) v64=$v64 v32=$v32"

# 7c. Live taskmgr.exe interception (must launch MacTaskMgr without recursion!)
Stop-MacDockProcesses
Start-Process "C:\Windows\System32\taskmgr.exe"
Start-Sleep -Seconds 3
$mtmProcs = @(Get-Process -Name "MacTaskMgr" -ErrorAction SilentlyContinue)
$shimProcs = @(Get-Process -Name "macdock-ifeo-shim" -ErrorAction SilentlyContinue)
$stockTm = @(Get-Process -Name "Taskmgr" -ErrorAction SilentlyContinue)
Record-Check "S07-IFEO" "Live taskmgr.exe launches MacTaskMgr with zero recursion" ($mtmProcs.Count -eq 1 -and $shimProcs.Count -eq 0 -and $stockTm.Count -eq 0) "MacTaskMgr=$($mtmProcs.Count) shim=$($shimProcs.Count) stock=$($stockTm.Count)"
Stop-MacDockProcesses

# 7d. LPE Manifest Poisoning Test (tamper prev_type/prev_val -> %TEMP%\evil.exe & expand_sz) -> must sanitize to Absent!
if (Test-Path $manifestPath) {
    $mObj = Get-Content -LiteralPath $manifestPath -Raw | ConvertFrom-Json
    foreach ($e in $mObj.entries) {
        if ($e.tag -eq "taskmgr_ifeo") {
            if ($e.view -eq "64") {
                $e.prev_type = "sz"
                $e.prev_val  = (Join-Path $env:TEMP "evil.exe")
            } else {
                $e.prev_type = "expand_sz"
                $e.prev_val  = "%TEMP%\evil32.exe"
            }
        }
    }
    $utf8NoBomTmp = New-Object System.Text.UTF8Encoding($false)
    [System.IO.File]::WriteAllText($manifestPath, ($mObj | ConvertTo-Json -Depth 10), $utf8NoBomTmp)
}
$rIfeoOff = Invoke-ExeWait -FilePath $instExe -ArgumentList @("--disable-ifeo", "--no-elevate")
Record-Check "S07-IFEO" "Disable sanitizes LPE-poisoned Sz & ExpandSz manifest & clears both views" ($rIfeoOff.ExitCode -eq 0 -and (Test-IfeoClean)) "exit=$($rIfeoOff.ExitCode) v64=$(Get-RegValueSafe HKLM View64 $IFEO_SUBKEY 'Debugger') v32=$(Get-RegValueSafe HKLM View32 $IFEO_SUBKEY 'Debugger')"

# 7f. Live Locked-Binary Atomic Update Test (MacTaskMgr.exe actively running inside Program Files!)
$null = Invoke-ExeWait -FilePath $instExe -ArgumentList @("--enable-ifeo", "--no-elevate", "--shim-src=$instShm", "--taskmgr-src=$instTm")
$pLockedTm = Start-Process -FilePath $pfTm -PassThru
Start-Sleep -Seconds 2
$rHotSwap = Invoke-ExeWait -FilePath $instExe -ArgumentList @("--enable-ifeo", "--no-elevate", "--shim-src=$instShm", "--taskmgr-src=$instTm")
$oldBins = @(Get-ChildItem -LiteralPath $pfDir -Filter "*.exe.old.*" -ErrorAction SilentlyContinue)
$lockedSurvived = -not $pLockedTm.HasExited
Stop-MacDockProcesses
$null = Invoke-ExeWait -FilePath $instExe -ArgumentList @("--disable-ifeo", "--no-elevate")
Record-Check "S07-IFEO" "Hot-swap IFEO binary while MacTaskMgr.exe is locked/running" ($rHotSwap.ExitCode -eq 0 -and $lockedSurvived -and (Test-Path $pfTm)) "exit=$($rHotSwap.ExitCode) oldBins=$($oldBins.Count) survived=$lockedSurvived"

# 7e. Offline .reg recovery without manifest
$rIfeoOn2 = Invoke-ExeWait -FilePath $instExe -ArgumentList @("--enable-ifeo", "--no-elevate", "--shim-src=$instShm", "--taskmgr-src=$instTm")
if (Test-Path $manifestPath) { Remove-Item -LiteralPath $manifestPath -Force }
$rRegImp = Invoke-ExeWait -FilePath "reg.exe" -ArgumentList @("import", $pfReg)
Record-Check "S07-IFEO" "Offline IFEO .reg clears both 64-bit & WOW6432Node views" ($rIfeoOn2.ExitCode -eq 0 -and $rRegImp.ExitCode -eq 0 -and (Test-IfeoClean)) "regExit=$($rRegImp.ExitCode)"

# ============================================================================
# SUITE 8: Nilesoft Shell Preset Sync, Backup Preservation & Symlink Trap
# ============================================================================
$mockNilesoft = Join-Path $WorkDir "MockNilesoft"
$mockImports  = Join-Path $mockNilesoft "imports"
New-Item -ItemType Directory -Path $mockImports -Force | Out-Null
Set-Content -Path (Join-Path $mockNilesoft "shell.dll") -Value "dummy" -Encoding Ascii
Set-Content -Path (Join-Path $mockNilesoft "shell.nss") -Value "ORIGINAL_SHELL_NSS" -Encoding Ascii
Set-Content -Path (Join-Path $mockImports "theme.nss")  -Value "ORIGINAL_THEME_NSS" -Encoding Ascii

$nilesoftSrc = Join-Path $InstallDir "nilesoft"
$rNs1 = Invoke-ExeWait -FilePath $instExe -ArgumentList @("--sync-nilesoft", "--no-elevate", "--nilesoft-src=$nilesoftSrc", "--nilesoft-dst=$mockNilesoft")
$bak1 = if (Test-Path (Join-Path $mockNilesoft "shell.nss.macdock.bak")) { (Get-Content (Join-Path $mockNilesoft "shell.nss.macdock.bak") -Raw).Trim() } else { "" }
$rNs2 = Invoke-ExeWait -FilePath $instExe -ArgumentList @("--sync-nilesoft", "--no-elevate", "--nilesoft-src=$nilesoftSrc", "--nilesoft-dst=$mockNilesoft")
$bak2 = if (Test-Path (Join-Path $mockNilesoft "shell.nss.macdock.bak")) { (Get-Content (Join-Path $mockNilesoft "shell.nss.macdock.bak") -Raw).Trim() } else { "" }
Record-Check "S08-Nilesoft" "Sync writes presets & preserves original .macdock.bak across re-sync" ($rNs1.ExitCode -eq 0 -and $rNs2.ExitCode -eq 0 -and $bak1 -eq "ORIGINAL_SHELL_NSS" -and $bak2 -eq "ORIGINAL_SHELL_NSS") "exit1=$($rNs1.ExitCode) exit2=$($rNs2.ExitCode) bak=$bak2"

# Symlink trap inside Nilesoft imports
$symTarget = Join-Path $WorkDir "outside_secret.txt"
Set-Content -LiteralPath $symTarget -Value "SECRET_OUTSIDE" -Encoding Ascii
Remove-Item -LiteralPath (Join-Path $mockImports "theme.nss") -Force
New-Item -ItemType SymbolicLink -Path (Join-Path $mockImports "theme.nss") -Target $symTarget | Out-Null
$rNsSym = Invoke-ExeWait -FilePath $instExe -ArgumentList @("--sync-nilesoft", "--no-elevate", "--nilesoft-src=$nilesoftSrc", "--nilesoft-dst=$mockNilesoft")
$secretIntact = ((Get-Content -LiteralPath $symTarget -Raw).Trim() -eq "SECRET_OUTSIDE")
Record-Check "S08-Nilesoft" "Refuses symlink overwrite inside Nilesoft imports" ($rNsSym.ExitCode -eq 1 -and $secretIntact) "exit=$($rNsSym.ExitCode) secretIntact=$secretIntact"

# ============================================================================
# SUITE 9: MacExplorer Stress (Unicode/Deep Paths, Recycle Bin, Single-Instance IPC)
# ============================================================================
$stressDir = Join-Path $WorkDir "Stress Dir 01"
New-Item -ItemType Directory -Path $stressDir -Force | Out-Null
for ($i = 1; $i -le 100; $i++) {
    Set-Content -Path (Join-Path $stressDir ("file_{0:D3}.txt" -f $i)) -Value "payload $i" -Encoding Ascii
}
$pMe1 = Start-Process -FilePath $instExp -ArgumentList @("`"$stressDir`"") -PassThru
Start-Sleep -Seconds 3
$me1Alive = -not $pMe1.HasExited
# Launch 2nd instance with --recycle-bin -> should forward via IPC pipe to 1st instance & exit
$pMe2 = Start-Process -FilePath $instExp -ArgumentList @("--recycle-bin") -PassThru
$me2Forwarded = $pMe2.WaitForExit(6000)
Start-Sleep -Seconds 1
$meProcs = @(Get-Process -Name "MacExplorer" -ErrorAction SilentlyContinue)
$meMemMB = if ($meProcs.Count -gt 0) { [math]::Round($meProcs[0].WorkingSet64 / 1MB, 1) } else { 0 }
Record-Check "S09-MacExplorer" "Launches 100-file dir, IPC forwards --recycle-bin & stays single-instance" ($me1Alive -and $me2Forwarded -and $meProcs.Count -eq 1) "alive=$me1Alive fwd=$me2Forwarded count=$($meProcs.Count) mem=${meMemMB}MB"
Stop-MacDockProcesses

# ============================================================================
# SUITE 10: MacTaskMgr Live Telemetry Stability & Memory Footprint
# ============================================================================
$pTm = Start-Process -FilePath $instTm -PassThru
Start-Sleep -Seconds 5
$tmAlive = -not $pTm.HasExited
$tmMemMB = if ($tmAlive) { [math]::Round((Get-Process -Id $pTm.Id).WorkingSet64 / 1MB, 1) } else { 0 }
Record-Check "S10-MacTaskMgr" "Runs 5s live telemetry without crash (<150MB WS)" ($tmAlive -and $tmMemMB -gt 0 -and $tmMemMB -lt 150) "alive=$tmAlive mem=${tmMemMB}MB"
Stop-MacDockProcesses

# ============================================================================
# SUITE 11: Worst-Case Emergency Full Restore (All Takeovers Active Simultaneously)
# ============================================================================
$null = Invoke-ExeWait -FilePath $instExe -ArgumentList @("--enable-explorer-l2", "--explorer-src=$instExp")
$null = Invoke-ExeWait -FilePath $instExe -ArgumentList @("--enable-ifeo", "--no-elevate", "--shim-src=$instShm", "--taskmgr-src=$instTm")
$pFull = Start-Process -FilePath $instExe -PassThru
Start-Sleep -Seconds 3
$rEmerg = Invoke-ExeWait -FilePath $instExe -ArgumentList @("--restore", "--no-elevate")
Start-Sleep -Seconds 1
$fullExited = $pFull.HasExited
$allRolledBack = ($rEmerg.ExitCode -eq 0) -and $fullExited -and ((Get-TaskbarVisible) -eq $true) -and (Test-ExplorerL2Clean) -and (Test-IfeoClean)
Record-Check "S11-Emergency" "--restore kills Dock & rolls back Taskbar + Explorer L2 + IFEO" $allRolledBack "exit=$($rEmerg.ExitCode) dockExited=$fullExited tb=$(Get-TaskbarVisible) expClean=$(Test-ExplorerL2Clean) ifeoClean=$(Test-IfeoClean)"

# ============================================================================
# SUITE 11B: Hostile Config/Taskbar-State Corruption Fuzzing & Concurrent CLI Race
# ============================================================================
# 11B-a. Corrupt config.json + bogus taskbar_state.txt bitmask + corrupt boot_guard.json -> must NOT crash!
$cfgPath = Join-Path $appDataDir "config.json"
$tbStatePath = Join-Path $appDataDir "taskbar_state.txt"
$bgPath = Join-Path $appDataDir "boot_guard.json"
Set-Content -LiteralPath $cfgPath -Value "{{{NOT_VALID_JSON!!!" -Encoding Ascii
Set-Content -LiteralPath $tbStatePath -Value "999999" -Encoding Ascii
Set-Content -LiteralPath $bgPath -Value "CORRUPT_BOOT_GUARD" -Encoding Ascii
$pFuzz = Start-Process -FilePath $instExe -PassThru
Start-Sleep -Seconds 4
$fuzzAlive = -not $pFuzz.HasExited
$corruptBak = @(Get-ChildItem -LiteralPath $appDataDir -Filter "config.json*corrupt*" -ErrorAction SilentlyContinue)
$rFuzzQuit = Invoke-ExeWait -FilePath $instExe -ArgumentList @("--restore", "--no-elevate")
Start-Sleep -Milliseconds 600
$fuzzRestored = ($rFuzzQuit.ExitCode -eq 0) -and ((Get-TaskbarVisible) -eq $true)
if (-not $pFuzz.HasExited) { Stop-Process -Id $pFuzz.Id -Force -ErrorAction SilentlyContinue }
Record-Check "S11B-Fuzz" "Survives corrupt config.json/boot_guard.json/invalid taskbar_state & restores" ($fuzzAlive -and $fuzzRestored) "alive=$fuzzAlive restored=$fuzzRestored corruptBak=$($corruptBak.Count)"

# 11B-b. Concurrent Nilesoft sync race (3 simultaneous invocations -> zero corruption, clean lock release)
$jobs = @()
for ($c = 1; $c -le 3; $c++) {
    $jobs += Start-Process -FilePath $instExe -ArgumentList @("--sync-nilesoft", "--no-elevate", "--nilesoft-src=$nilesoftSrc", "--nilesoft-dst=$mockNilesoft") -PassThru -WindowStyle Hidden
}
foreach ($j in $jobs) { [void]$j.WaitForExit(15000) }
$lockRemains = Test-Path (Join-Path $mockNilesoft ".macdock-nilesoft.lock")
$tmpRemains  = @(Get-ChildItem -LiteralPath $mockNilesoft -Recurse -Filter "*.tmp*" -ErrorAction SilentlyContinue).Count
$bakStillOrig = ((Get-Content (Join-Path $mockNilesoft "shell.nss.macdock.bak") -Raw).Trim() -eq "ORIGINAL_SHELL_NSS")
Record-Check "S11B-Race" "3x concurrent --sync-nilesoft leaves zero stale lock/tmp & intact backup" ((-not $lockRemains) -and ($tmpRemains -eq 0) -and $bakStillOrig) "lock=$lockRemains tmp=$tmpRemains bakOrig=$bakStillOrig"

# 11B-c. Live Visual Desktop Screenshot with MacDock + MacExplorer (--recycle-bin) running!
try {
    Add-Type -AssemblyName System.Windows.Forms
    Add-Type -AssemblyName System.Drawing
    $pVisDock = Start-Process -FilePath $instExe -PassThru
    Start-Sleep -Seconds 3
    $pVisExp = Start-Process -FilePath $instExp -ArgumentList @("--recycle-bin") -PassThru
    Start-Sleep -Seconds 3
    $bounds = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
    $bmp = New-Object System.Drawing.Bitmap($bounds.Width, $bounds.Height)
    $gfx = [System.Drawing.Graphics]::FromImage($bmp)
    $gfx.CopyFromScreen($bounds.Location, [System.Drawing.Point]::Empty, $bounds.Size)
    $shotPath = Join-Path $ReportDir "win11-live-desktop.png"
    $bmp.Save($shotPath, [System.Drawing.Imaging.ImageFormat]::Png)
    $gfx.Dispose()
    $bmp.Dispose()
    Stop-Process -Id $pVisExp.Id -Force -ErrorAction SilentlyContinue
    $null = Invoke-ExeWait -FilePath $instExe -ArgumentList @("--restore", "--no-elevate")
    $shotOk = (Test-Path $shotPath) -and ((Get-Item $shotPath).Length -gt 10000)
    Record-Check "S11B-Visual" "Captured live Win11 desktop screenshot with MacDock + MacExplorer" $shotOk "size=$((Get-Item $shotPath -ErrorAction SilentlyContinue).Length)"
} catch {
    Record-Check "S11B-Visual" "Captured live Win11 desktop screenshot with MacDock + MacExplorer" $false "err=$($_.Exception.Message)"
}

# ============================================================================
# SUITE 12: Silent Uninstall With Active L2 + Unrelated User File Preservation
# ============================================================================
$userKeepFile = Join-Path $InstallDir "my_important_notes.txt"
Set-Content -Path $userKeepFile -Value "USER_DATA_MUST_SURVIVE_UNINSTALL" -Encoding Ascii
$null = Invoke-ExeWait -FilePath $instExe -ArgumentList @("--enable-explorer-l2", "--explorer-src=$instExp")
$null = Invoke-ExeWait -FilePath $instExe -ArgumentList @("--enable-ifeo", "--no-elevate", "--shim-src=$instShm", "--taskmgr-src=$instTm")
$pPreUn = Start-Process -FilePath $instExe -PassThru
Start-Sleep -Seconds 3

# Run Uninstall.exe --uninstall --silent
$rUni = Invoke-ExeWait -FilePath $instUni -ArgumentList @("--uninstall", "--silent")
Start-Sleep -Seconds 4  # Wait for self-delete cmd (ping -n 3)

$binRemoved    = (-not (Test-Path $instExe)) -and (-not (Test-Path $instExp)) -and (-not (Test-Path $instTm)) -and (-not (Test-Path $instShm))
$userPreserved = (Test-Path $userKeepFile) -and ((Get-Content $userKeepFile -Raw).Trim() -eq "USER_DATA_MUST_SURVIVE_UNINSTALL")
$regCleaned    = (Get-RegValueSafe HKCU View64 "Software\Microsoft\Windows\CurrentVersion\Run" "MacDock") -eq "<ABSENT>" -and
                 (Get-RegValueSafe HKCU View64 "Software\Microsoft\Windows\CurrentVersion\Uninstall\MacDock" "UninstallString") -eq "<ABSENT>"
$sysRestored   = ((Get-TaskbarVisible) -eq $true) -and (Test-ExplorerL2Clean) -and (Test-IfeoClean)
Record-Check "S12-Uninstall" "Silent uninstall rolls back all L2, removes MacDock bins/reg & preserves user file" ($rUni.ExitCode -eq 0 -and $binRemoved -and $userPreserved -and $regCleaned -and $sysRestored) "exit=$($rUni.ExitCode) binRemoved=$binRemoved userPreserved=$userPreserved regCleaned=$regCleaned sysRestored=$sysRestored"

# ============================================================================
# Generate Markdown Report (UTF-8 without BOM)
# ============================================================================
$EndTime = Get-Date
$Duration = [math]::Round(($EndTime - $StartTime).TotalSeconds, 1)
$PassCount = @($Results | Where-Object { $_.Status -eq "PASS" }).Count
$FailCount = @($Results | Where-Object { $_.Status -eq "FAIL" }).Count
$TotalCount = $Results.Count

$md = New-Object System.Text.StringBuilder
[void]$md.AppendLine("# MacDock Win11 Destructive Test Report")
[void]$md.AppendLine("")
[void]$md.AppendLine("- **Timestamp**: $($EndTime.ToString('yyyy-MM-dd HH:mm:ss'))")
$osVer = [Environment]::OSVersion.VersionString
$bt = [char]96
[void]$md.AppendLine("- **Environment**: User=${bt}$currentUser${bt} | Admin=${bt}$isAdmin${bt} | OS=${bt}$osVer${bt}")
[void]$md.AppendLine("- **Duration**: ${Duration}s")
[void]$md.AppendLine("- **Summary**: **$PassCount / $TotalCount PASSED**, **$FailCount FAILED**")
[void]$md.AppendLine("")
[void]$md.AppendLine("| Suite | Test Case | Status | Detail |")
[void]$md.AppendLine("|---|---|---|---|")
foreach ($row in $Results) {
    $safeDetail = ($row.Detail -replace '\|', '\/' -replace '\r?\n', ' ')
    [void]$md.AppendLine("| $($row.Suite) | $($row.Case) | **$($row.Status)** | $safeDetail |")
}

$reportPath = Join-Path $ReportDir "destructive-test-report.md"
$utf8NoBom = New-Object System.Text.UTF8Encoding($false)
[System.IO.File]::WriteAllText($reportPath, $md.ToString(), $utf8NoBom)

Write-Host ""
Write-Host "============================================================" -ForegroundColor Cyan
Write-Host " DONE: $PassCount / $TotalCount PASSED, $FailCount FAILED (${Duration}s)" -ForegroundColor $(if ($FailCount -eq 0) { "Green" } else { "Red" })
Write-Host " Report saved to: $reportPath" -ForegroundColor Cyan
Write-Host "============================================================" -ForegroundColor Cyan

if ($FailCount -gt 0) { exit 1 } else { exit 0 }
