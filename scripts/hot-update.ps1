<#
.SYNOPSIS
    Decoupled, per-app zero-interference hot-update script for MacDock, MacExplorer, and MacTaskMgr.
.DESCRIPTION
    Rebuilds, smoke-tests, swaps, and detached-relaunches ONLY the selected app(s) so updating
    MacExplorer or MacTaskMgr never closes MacDock, and updating MacDock never closes MacExplorer
    or MacTaskMgr (and never wipes dist\MacDock-v0.1.0-portable\data\).
.EXAMPLE
    .\scripts\hot-update.ps1 -Target explorer
    .\scripts\hot-update.ps1 -Target taskmgr
    .\scripts\hot-update.ps1 -Target dock
    .\scripts\hot-update.ps1 -Target all
#>
[CmdletBinding()]
param(
    [ValidateSet("dock", "explorer", "taskmgr", "all")]
    [string]$Target = "explorer",
    [switch]$SkipSmokeTest,
    [switch]$NoLaunch,
    [switch]$SkipIfeoSync
)

$ErrorActionPreference = "Stop"
$Root = Split-Path -Parent $PSScriptRoot
Push-Location $Root

function Start-DetachedGui {
    param(
        [Parameter(Mandatory)][string]$ExePath,
        [Parameter(Mandatory)][string]$WorkDir
    )
    $res = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{
        CommandLine      = "`"$ExePath`""
        CurrentDirectory = $WorkDir
    }
    if ($res.ReturnValue -ne 0) {
        throw "Failed to spawn detached process $ExePath (ReturnValue=$($res.ReturnValue))"
    }
    return $res.ProcessId
}

function Update-SingleApp {
    param(
        [Parameter(Mandatory)][string]$CargoPkg,
        [Parameter(Mandatory)][string]$BuiltBinName,
        [Parameter(Mandatory)][string]$ProcName,
        [Parameter(Mandatory)][string]$DistExeName,
        [Parameter(Mandatory)][string]$PrimaryDir,
        [string]$MirrorDir = ""
    )

    Write-Host "`n=== Hot-Updating $ProcName ($CargoPkg) ===" -ForegroundColor Cyan
    cargo build --release -p $CargoPkg
    if ($LASTEXITCODE -ne 0) { throw "cargo build --release -p $CargoPkg failed" }

    $TargetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $Root "target" }
    $BuiltExe = Join-Path $TargetDir "release\$BuiltBinName"
    if (-not (Test-Path $BuiltExe)) { throw "Missing release binary: $BuiltExe" }

    if (-not $SkipSmokeTest) {
        Write-Host "  [1/3] Running --smoke-test before touching running process..." -ForegroundColor Yellow
        $smokeDir = Join-Path ([System.IO.Path]::GetTempPath()) ("MacDock_HotSmoke_" + [guid]::NewGuid().ToString("N"))
        try {
            New-Item -ItemType Directory -Path $smokeDir -Force | Out-Null
            $smokeExe = Join-Path $smokeDir $DistExeName
            Copy-Item $BuiltExe $smokeExe -Force
            if ($ProcName -eq "MacDock") {
                Set-Content -Path (Join-Path $smokeDir "portable.flag") -Value "portable=1" -Encoding Ascii
            }
            $p = Start-Process -FilePath $smokeExe -ArgumentList "--smoke-test" -Wait -PassThru
            if ($p.ExitCode -ne 0) { throw "$ProcName --smoke-test failed (exit=$($p.ExitCode))" }
        } finally {
            if (Test-Path $smokeDir) { Remove-Item $smokeDir -Recurse -Force -ErrorAction SilentlyContinue }
        }
        Write-Host "        Smoke test PASS." -ForegroundColor DarkGreen
    }

    Write-Host "  [2/3] Stopping ONLY $ProcName (other apps stay alive)..." -ForegroundColor Yellow
    $running = Get-Process -Name $ProcName -ErrorAction SilentlyContinue
    if ($running) {
        $running | Stop-Process -Force -ErrorAction SilentlyContinue
        Start-Sleep -Milliseconds 350
    }

    New-Item -ItemType Directory -Path $PrimaryDir -Force | Out-Null
    $PrimaryExe = Join-Path $PrimaryDir $DistExeName
    Copy-Item $BuiltExe $PrimaryExe -Force
    Write-Host "        Updated $PrimaryExe" -ForegroundColor DarkGreen

    if ($MirrorDir -and (Test-Path $MirrorDir)) {
        try {
            $MirrorExe = Join-Path $MirrorDir $DistExeName
            Copy-Item $BuiltExe $MirrorExe -Force
            Write-Host "        Mirrored $MirrorExe" -ForegroundColor DarkGray
        } catch {
            Write-Warning "Mirror copy to $MirrorDir skipped: $($_.Exception.Message)"
        }
    }

    if (-not $NoLaunch) {
        Write-Host "  [3/3] Relaunching $ProcName detached..." -ForegroundColor Yellow
        $newPid = Start-DetachedGui -ExePath $PrimaryExe -WorkDir $PrimaryDir
        Write-Host "        Live: $ProcName PID=$newPid ($PrimaryExe)" -ForegroundColor Green
    }
}

function Test-TaskMgrIfeoActive {
    foreach ($regPath in @(
        "HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Image File Execution Options\Taskmgr.exe",
        "HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows NT\CurrentVersion\Image File Execution Options\Taskmgr.exe"
    )) {
        try {
            $item = Get-ItemProperty -Path $regPath -Name Debugger -ErrorAction Stop
            if ($item.Debugger -and $item.Debugger.Trim().Length -gt 0) {
                return $true
            }
        } catch {
            # Key or value absent
        }
    }
    return $false
}

function Sync-TaskMgrIfeoProgramFiles {
    param(
        [Parameter(Mandatory)][string]$PortableDir,
        [Parameter(Mandatory)][string]$TaskMgrExe,
        [switch]$SkipSmokeTest
    )

    if (-not (Test-TaskMgrIfeoActive)) {
        Write-Host "  [IFEO] Task Manager IFEO is inactive; skipping C:\Program Files\MacDock sync." -ForegroundColor DarkGray
        return
    }

    Write-Host "`n=== Syncing Active IFEO Copies to C:\Program Files\MacDock ===" -ForegroundColor Cyan
    cargo build --release -p macdock-ifeo-shim
    if ($LASTEXITCODE -ne 0) { throw "cargo build --release -p macdock-ifeo-shim failed" }

    $TargetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $Root "target" }
    $BuiltShim = Join-Path $TargetDir "release\macdock-ifeo-shim.exe"
    if (-not (Test-Path $BuiltShim)) { throw "Missing release binary: $BuiltShim" }

    if (-not $SkipSmokeTest) {
        $p = Start-Process -FilePath $BuiltShim -ArgumentList "--smoke-test" -Wait -PassThru
        if ($p.ExitCode -ne 0) { throw "macdock-ifeo-shim --smoke-test failed (exit=$($p.ExitCode))" }
    }

    if (Test-Path $PortableDir) {
        try {
            Copy-Item $BuiltShim (Join-Path $PortableDir "macdock-ifeo-shim.exe") -Force
        } catch {
            Write-Warning "Mirror copy of macdock-ifeo-shim.exe to $PortableDir skipped: $($_.Exception.Message)"
        }
    }

    $DockExe = Join-Path $PortableDir "MacDock.exe"
    if (-not (Test-Path $DockExe)) {
        $DockExe = Join-Path $TargetDir "release\winbar-a.exe"
    }
    if (-not (Test-Path $DockExe)) {
        throw "Cannot sync IFEO: MacDock.exe not found in $PortableDir or $TargetDir\release"
    }

    $ManifestDir = Join-Path $PortableDir "data"
    Write-Host "  Triggering UAC-elevated IFEO sync via MacDock.exe --enable-ifeo..." -ForegroundColor Yellow
    $syncProc = Start-Process -FilePath $DockExe -ArgumentList @(
        "--enable-ifeo",
        "--manifest-dir=$ManifestDir",
        "--shim-src=$BuiltShim",
        "--taskmgr-src=$TaskMgrExe"
    ) -Wait -PassThru
    if ($syncProc.ExitCode -ne 0) {
        throw "IFEO Program Files sync failed or UAC cancelled (exit=$($syncProc.ExitCode)). Use -SkipIfeoSync to bypass."
    }
    Write-Host "  [IFEO] Synced MacTaskMgr.exe + macdock-ifeo-shim.exe to C:\Program Files\MacDock." -ForegroundColor Green
}

try {
    $CargoToml = Get-Content (Join-Path $Root "Cargo.toml") -Raw
    $Version = if ($CargoToml -match '(?m)^version\s*=\s*"([^"]+)"') { $Matches[1] } else { "0.1.0" }
    $DistDir = Join-Path $Root "dist"
    $PortableDir = Join-Path $DistDir "MacDock-v$Version-portable"
    $ExplorerDir = Join-Path $DistDir "MacExplorer"
    $TaskMgrDir = Join-Path $DistDir "MacTaskMgr"

    switch ($Target) {
        "explorer" {
            Update-SingleApp -CargoPkg "macexplorer" -BuiltBinName "macexplorer.exe" -ProcName "MacExplorer" `
                -DistExeName "MacExplorer.exe" -PrimaryDir $ExplorerDir -MirrorDir $PortableDir
        }
        "taskmgr" {
            Update-SingleApp -CargoPkg "mactaskmgr" -BuiltBinName "mactaskmgr.exe" -ProcName "MacTaskMgr" `
                -DistExeName "MacTaskMgr.exe" -PrimaryDir $TaskMgrDir -MirrorDir $PortableDir
            if (-not $SkipIfeoSync) {
                Sync-TaskMgrIfeoProgramFiles -PortableDir $PortableDir -TaskMgrExe (Join-Path $TaskMgrDir "MacTaskMgr.exe") -SkipSmokeTest:$SkipSmokeTest
            } else {
                Write-Host "  [IFEO] Skipped Program Files sync (-SkipIfeoSync)." -ForegroundColor DarkYellow
            }
        }
        "dock" {
            Update-SingleApp -CargoPkg "winbar-a" -BuiltBinName "winbar-a.exe" -ProcName "MacDock" `
                -DistExeName "MacDock.exe" -PrimaryDir $PortableDir
        }
        "all" {
            Update-SingleApp -CargoPkg "winbar-a" -BuiltBinName "winbar-a.exe" -ProcName "MacDock" `
                -DistExeName "MacDock.exe" -PrimaryDir $PortableDir
            Update-SingleApp -CargoPkg "macexplorer" -BuiltBinName "macexplorer.exe" -ProcName "MacExplorer" `
                -DistExeName "MacExplorer.exe" -PrimaryDir $ExplorerDir -MirrorDir $PortableDir
            Update-SingleApp -CargoPkg "mactaskmgr" -BuiltBinName "mactaskmgr.exe" -ProcName "MacTaskMgr" `
                -DistExeName "MacTaskMgr.exe" -PrimaryDir $TaskMgrDir -MirrorDir $PortableDir
            if (-not $SkipIfeoSync) {
                Sync-TaskMgrIfeoProgramFiles -PortableDir $PortableDir -TaskMgrExe (Join-Path $TaskMgrDir "MacTaskMgr.exe") -SkipSmokeTest:$SkipSmokeTest
            } else {
                Write-Host "  [IFEO] Skipped Program Files sync (-SkipIfeoSync)." -ForegroundColor DarkYellow
            }
        }
    }
} finally {
    Pop-Location
}
