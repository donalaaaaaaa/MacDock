<#
.SYNOPSIS
    Decoupled, per-app zero-interference hot-update script for MacDock, MacExplorer, and MacTaskMgr.
.DESCRIPTION
    Rebuilds, smoke-tests, swaps, and detached-relaunches ONLY the selected app(s) so updating
    MacExplorer or MacTaskMgr never closes MacDock, and updating MacDock never closes MacExplorer
    or MacTaskMgr (and never wipes dist\MacDock-v1.0.0-beta.1-portable\data\).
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
. (Join-Path $PSScriptRoot "staging.ps1")
$Root = Split-Path -Parent $PSScriptRoot

# --quit posts WM_CLOSE to the first WinBarACtrl. Match the PID as well so that
# a second installation (or an app with the same name) cannot be closed.
if (-not ("MacDock.HotUpdate" -as [type])) {
    Add-Type -Namespace MacDock -Name HotUpdate -MemberDefinition @'
[DllImport("user32.dll", CharSet = CharSet.Unicode)]
private static extern IntPtr FindWindowEx(IntPtr parent, IntPtr after, string windowClass, string title);
[DllImport("user32.dll")]
private static extern uint GetWindowThreadProcessId(IntPtr hwnd, out int processId);
[DllImport("user32.dll", CharSet = CharSet.Unicode)]
private static extern bool PostMessage(IntPtr hwnd, uint msg, IntPtr wp, IntPtr lp);

public static bool RequestClose(int processId, string windowClass) {
    IntPtr hwnd = IntPtr.Zero;
    bool sent = false;
    while ((hwnd = FindWindowEx(IntPtr.Zero, hwnd, windowClass, null)) != IntPtr.Zero) {
        int owner;
        if (GetWindowThreadProcessId(hwnd, out owner) != 0 && owner == processId) {
            if (PostMessage(hwnd, 0x0010, IntPtr.Zero, IntPtr.Zero)) { // WM_CLOSE
                sent = true;
            }
        }
    }
    return sent;
}

[DllImport("shell32.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
private static extern IntPtr CommandLineToArgvW(string commandLine, out int count);
[DllImport("kernel32.dll")]
private static extern IntPtr LocalFree(IntPtr memory);

public static bool ArgumentsMatch(string arguments, string[] expected) {
    int count;
    IntPtr argv = CommandLineToArgvW("MacDock.exe " + arguments, out count);
    if (argv == IntPtr.Zero) return false;
    try {
        if (count != expected.Length + 1) return false;
        for (int i = 0; i < expected.Length; i++) {
            IntPtr arg = Marshal.ReadIntPtr(argv, (i + 1) * IntPtr.Size);
            if (Marshal.PtrToStringUni(arg) != expected[i]) return false;
        }
        return true;
    } finally {
        LocalFree(argv);
    }
}
'@
}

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
        [Parameter(Mandatory)][string]$ProcName,
        [Parameter(Mandatory)][string]$WindowClass,
        [Parameter(Mandatory)][string]$PrimaryDir,
        [string]$MirrorDir = ""
    )

    Write-Host "`n=== Hot-Updating $ProcName ($CargoPkg) ===" -ForegroundColor Cyan
    cargo build --release --locked -p $CargoPkg
    if ($LASTEXITCODE -ne 0) { throw "cargo build --release -p $CargoPkg failed" }

    $TargetDir = if ($env:CARGO_TARGET_DIR) { (Get-Item -LiteralPath $env:CARGO_TARGET_DIR).FullName } else { Join-Path $Root "target" }
    $BuiltExe = Join-Path $TargetDir "release\$CargoPkg.exe"
    $DistExeName = "$ProcName.exe"
    if (-not (Test-Path -LiteralPath $BuiltExe -PathType Leaf)) { throw "Missing release binary: $BuiltExe" }

    if (-not $SkipSmokeTest) {
        Write-Host "  [1/3] Running --smoke-test before touching running process..." -ForegroundColor Yellow
        $smokeStage = New-MacDockStage -Purpose HotSmoke
        try {
            $smokeDir = $smokeStage.Path
            $smokeExe = Join-Path $smokeDir $DistExeName
            Copy-Item -LiteralPath $BuiltExe -Destination $smokeExe -Force
            if ($ProcName -eq "MacDock") {
                Set-Content -LiteralPath (Join-Path $smokeDir "portable.flag") -Value "portable=1" -Encoding Ascii
            }
            $p = Start-Process -FilePath $smokeExe -ArgumentList "--smoke-test" -WindowStyle Hidden -Wait -PassThru
            if ($p.ExitCode -ne 0) { throw "$ProcName --smoke-test failed (exit=$($p.ExitCode))" }
        } finally {
            Remove-MacDockStage -Stage $smokeStage
        }
        Write-Host "        Smoke test PASS." -ForegroundColor DarkGreen
    }

    $sync = $null
    if ($ProcName -eq "MacTaskMgr" -and -not $SkipIfeoSync) {
        $sync = Get-TaskMgrIfeoUpdate -PortableDir $MirrorDir -TaskMgrExe $BuiltExe -TargetDir $TargetDir
    }

    New-Item -ItemType Directory -Path $PrimaryDir -Force | Out-Null
    $PrimaryExe = Join-Path $PrimaryDir $DistExeName
    $folders = @($PrimaryDir)
    if ($MirrorDir -and (Test-Path -LiteralPath $MirrorDir -PathType Container)) {
        $folders += $MirrorDir
    }
    $targetPaths = @($folders | ForEach-Object { Join-Path $_ $DistExeName })
    $sources = [ordered]@{ $DistExeName = $BuiltExe }
    if ($sync) {
        $targetPaths += $sync.SystemExe
        $sources["macdock-ifeo-shim.exe"] = $sync.Shim
    }

    # Stage every local copy on its destination volume before requesting exit.
    $updateId = [guid]::NewGuid().ToString("N")
    $files = foreach ($folder in $folders) {
        foreach ($name in $sources.Keys) {
            $path = Join-Path $folder $name
            [pscustomobject]@{
                Source = $sources[$name]
                Path = $path
                Staged = "$path.$updateId.tmp"
                Backup = "$path.$updateId.bak"
                Created = $false
            }
        }
    }

    $stopped = @()
    $synced = $false
    try {
        foreach ($file in $files) {
            [IO.File]::Copy($file.Source, $file.Staged)
        }
        Write-Host "  [2/3] Requesting normal exit of $ProcName..." -ForegroundColor Yellow
        foreach ($instance in (Get-Process -Name $ProcName -ErrorAction SilentlyContinue)) {
            $image = $null
            try { $image = $instance.Path } catch { continue }
            if (-not $image -or $targetPaths -notcontains $image -or $instance.HasExited) { continue }
            if (-not [MacDock.HotUpdate]::RequestClose($instance.Id, $WindowClass) -and -not $instance.HasExited) {
                throw "Cannot request normal exit of $image (PID=$($instance.Id)). Close it and retry."
            }
            if (-not $instance.WaitForExit(5000)) {
                throw "Timed out waiting for $image (PID=$($instance.Id)). Close it and retry."
            }
            $stopped += $image
        }
        foreach ($file in $files) {
            $replaced = $false
            for ($attempt = 1; $attempt -le 5; $attempt++) {
                try {
                    if ([IO.File]::Exists($file.Path)) {
                        [IO.File]::Replace($file.Staged, $file.Path, $file.Backup)
                    } else {
                        [IO.File]::Move($file.Staged, $file.Path)
                        $file.Created = $true
                    }
                    $replaced = $true
                    break
                } catch [IO.IOException] {
                    if ($attempt -eq 5) { throw }
                    Start-Sleep -Milliseconds (100 * $attempt)
                }
            }
            if (-not $replaced) { throw "Failed to replace $($file.Path)" }
        }
        if ($sync) {
            $syncProc = Start-Process -FilePath $sync.DockExe -ArgumentList $sync.Arguments -WindowStyle Hidden -Wait -PassThru
            if ($syncProc.ExitCode -ne 0) {
                throw "IFEO sync failed or UAC cancelled (exit=$($syncProc.ExitCode)). Retry -Target taskmgr."
            }
            $synced = $true
        }
        Write-Host "  [3/3] Updated $PrimaryExe" -ForegroundColor DarkGreen
        if (-not $NoLaunch) {
            $newPid = Start-DetachedGui -ExePath $PrimaryExe -WorkDir $PrimaryDir
            Write-Host "        Live: $ProcName PID=$newPid ($PrimaryExe)" -ForegroundColor Green
        }
    } catch {
        if ($synced) {
            # Both versions already match. Keep the backups if only the relaunch failed.
            Write-Warning "IFEO sync completed. Start $PrimaryExe manually. Backup suffix: .$updateId.bak"
            throw
        }
        foreach ($file in $files) {
            try {
                if ([IO.File]::Exists($file.Backup)) {
                    if ([IO.File]::Exists($file.Path)) {
                        [IO.File]::Replace($file.Backup, $file.Path, $file.Staged)
                    } else {
                        [IO.File]::Move($file.Backup, $file.Path)
                    }
                } elseif ($file.Created) {
                    [IO.File]::Delete($file.Path)
                }
            } catch {
                Write-Warning "Restore failed for $($file.Path). Check $($file.Backup). $($_.Exception.Message)"
            }
        }
        if (-not $NoLaunch) {
            foreach ($image in $stopped) {
                try {
                    Start-DetachedGui -ExePath $image -WorkDir (Split-Path -Parent $image) | Out-Null
                } catch {
                    Write-Warning "Restart $image manually. $($_.Exception.Message)"
                }
            }
        }
        throw
    } finally {
        foreach ($file in $files) {
            Remove-Item -LiteralPath $file.Staged -Force -ErrorAction SilentlyContinue
        }
    }
    foreach ($file in $files) {
        Remove-Item -LiteralPath $file.Backup -Force -ErrorAction SilentlyContinue
    }
}

function Test-TaskMgrIfeoActive {
    param([string]$SystemDir)

    $owned = @(
        (Join-Path $SystemDir "macdock-ifeo-shim.exe"),
        (Join-Path $SystemDir "MacTaskMgr.exe")
    )
    $active = $false
    foreach ($regPath in @(
        "HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Image File Execution Options\Taskmgr.exe",
        "HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows NT\CurrentVersion\Image File Execution Options\Taskmgr.exe"
    )) {
        try {
            $item = Get-ItemProperty -LiteralPath $regPath -ErrorAction Stop
        } catch [System.Management.Automation.ItemNotFoundException] {
            continue
        }
        $debuggerProp = $item.PSObject.Properties["Debugger"]
        $debugger = if ($null -ne $debuggerProp) { ([string]$debuggerProp.Value).Trim().Trim('"') } else { "" }
        if (-not $debugger) { continue }
        if ($owned -notcontains $debugger) {
            Write-Warning "Skipping IFEO sync: another debugger owns $regPath."
            return $false
        }
        $active = $true
    }
    return $active
}

function Get-TaskMgrIfeoUpdate {
    param(
        [Parameter(Mandatory)][string]$PortableDir,
        [Parameter(Mandatory)][string]$TaskMgrExe,
        [Parameter(Mandatory)][string]$TargetDir
    )

    $programRoot = if ($env:ProgramW6432) { $env:ProgramW6432 } else { $env:ProgramFiles }
    $systemDir = Join-Path $programRoot "MacDock"
    if (-not (Test-TaskMgrIfeoActive -SystemDir $systemDir)) { return }

    Write-Host "  [IFEO] Preparing sync to $systemDir..." -ForegroundColor Cyan
    cargo build --release --locked -p macdock-ifeo-shim | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "cargo build --release -p macdock-ifeo-shim failed" }

    $BuiltShim = Join-Path $TargetDir "release\macdock-ifeo-shim.exe"
    if (-not (Test-Path -LiteralPath $BuiltShim -PathType Leaf)) { throw "Missing release binary: $BuiltShim" }

    if (-not $SkipSmokeTest) {
        $p = Start-Process -FilePath $BuiltShim -ArgumentList "--smoke-test" -WindowStyle Hidden -Wait -PassThru
        if ($p.ExitCode -ne 0) { throw "macdock-ifeo-shim --smoke-test failed (exit=$($p.ExitCode))" }
    }

    $DockExe = Join-Path $PortableDir "MacDock.exe"
    if (-not (Test-Path -LiteralPath $DockExe -PathType Leaf)) {
        $DockExe = Join-Path $TargetDir "release\winbar-a.exe"
    }
    if (-not (Test-Path -LiteralPath $DockExe -PathType Leaf)) {
        throw "Cannot sync IFEO: MacDock.exe not found in $PortableDir or $TargetDir\release"
    }

    $ManifestDir = Join-Path $PortableDir "data"
    $arguments = [string[]]@(
        "--enable-ifeo",
        "--manifest-dir=$ManifestDir",
        "--shim-src=$BuiltShim",
        "--taskmgr-src=$TaskMgrExe"
    )
    # Start-Process joins an array with spaces. Pass one quoted line and check
    # its Windows argv round trip before closing or replacing any instance.
    $commandLine = ($arguments | ForEach-Object { '"{0}"' -f $_ }) -join ' '
    if (-not [MacDock.HotUpdate]::ArgumentsMatch($commandLine, $arguments)) {
        throw "Invalid IFEO source or manifest arguments."
    }
    return [pscustomobject]@{
        DockExe = $DockExe
        Arguments = $commandLine
        Shim = $BuiltShim
        SystemExe = Join-Path $systemDir "MacTaskMgr.exe"
    }
}

Push-Location $Root
try {
    $CargoToml = Get-Content (Join-Path $Root "Cargo.toml") -Raw
    $Version = if ($CargoToml -match '(?m)^version\s*=\s*"([^"]+)"') { $Matches[1] } else { "1.0.0-beta.1" }
    $DistDir = Join-Path $Root "dist"
    $PortableDir = Join-Path $DistDir "MacDock-v$Version-portable"
    $ExplorerDir = Join-Path $DistDir "MacExplorer"
    $TaskMgrDir = Join-Path $DistDir "MacTaskMgr"

    if ($Target -in "dock", "all") {
        Update-SingleApp -CargoPkg "winbar-a" -ProcName "MacDock" -WindowClass "WinBarACtrl" -PrimaryDir $PortableDir
    }
    if ($Target -in "explorer", "all") {
        Update-SingleApp -CargoPkg "macexplorer" -ProcName "MacExplorer" -WindowClass "MacExplorerGlassWnd" `
            -PrimaryDir $ExplorerDir -MirrorDir $PortableDir
    }
    if ($Target -in "taskmgr", "all") {
        Update-SingleApp -CargoPkg "mactaskmgr" -ProcName "MacTaskMgr" -WindowClass "MacTaskMgrGlassWnd" `
            -PrimaryDir $TaskMgrDir -MirrorDir $PortableDir
    }
} finally {
    Pop-Location
}
