[CmdletBinding()]
param(
    [switch]$SkipTests,
    [switch]$SkipSmokeTest
)

$ErrorActionPreference = "Stop"
. (Join-Path $PSScriptRoot "staging.ps1")
$Root = Split-Path -Parent $PSScriptRoot
$PreviousPayloads = @{}
Push-Location $Root

try {
    $CargoToml = Get-Content (Join-Path $Root "Cargo.toml") -Raw
    if ($CargoToml -match '(?m)^version\s*=\s*"([^"]+)"') {
        $Version = $Matches[1]
    } else {
        $Version = "1.0.0-beta.1"
    }

    Write-Host "=== MacDock v$Version Release Build ===" -ForegroundColor Cyan

    Write-Host "[1/5] Building release MacDock + MacTaskMgr + MacExplorer + IFEO shim binaries..." -ForegroundColor Yellow
    cargo build --release --locked -p winbar-a -p mactaskmgr -p macexplorer -p macdock-ifeo-shim
    if ($LASTEXITCODE -ne 0) { throw "cargo build --release failed" }

    $TargetDir = if ($env:CARGO_TARGET_DIR) { (Get-Item -LiteralPath $env:CARGO_TARGET_DIR).FullName } else { Join-Path $Root "target" }
    $RawExe = Join-Path $TargetDir "release\winbar-a.exe"
    $TaskMgrExe = Join-Path $TargetDir "release\mactaskmgr.exe"
    $ExplorerExe = Join-Path $TargetDir "release\macexplorer.exe"
    $IfeoShimExe = Join-Path $TargetDir "release\macdock-ifeo-shim.exe"
    $Payloads = @{
        MACDOCK_PAYLOAD_EXE = $RawExe
        MACDOCK_PAYLOAD_TASKMGR_EXE = $TaskMgrExe
        MACDOCK_PAYLOAD_EXPLORER_EXE = $ExplorerExe
        MACDOCK_PAYLOAD_IFEO_SHIM_EXE = $IfeoShimExe
    }
    foreach ($name in $Payloads.Keys) {
        $path = $Payloads[$name]
        if (-not (Test-Path -LiteralPath $path -PathType Leaf)) { throw "Missing release binary: $path" }
        $PreviousPayloads[$name] = [Environment]::GetEnvironmentVariable($name)
        [Environment]::SetEnvironmentVariable($name, $path)
    }

    if (-not $SkipTests) {
        Write-Host "[2/5] Testing the entire workspace with release payloads..." -ForegroundColor Yellow
        cargo test --workspace --locked
        if ($LASTEXITCODE -ne 0) { throw "cargo test --workspace failed" }
    }

    $DistDir = Join-Path $Root "dist"
    New-Item -ItemType Directory -Path $DistDir -Force | Out-Null
    $PortableName = "MacDock-v$Version-portable"
    $PortableDir = Join-Path $DistDir $PortableName
    $ExplorerDir = Join-Path $DistDir "MacExplorer"
    $TaskMgrDir = Join-Path $DistDir "MacTaskMgr"
    $PortableZip = Join-Path $DistDir "$PortableName.zip"
    $SetupOut = Join-Path $DistDir "MacDock-Setup-v$Version.exe"

    Write-Host "[3/5] Staging Portable Edition ($PortableName) & standalone companion folders..." -ForegroundColor Yellow
    # Stage into a clean temporary directory for the .zip archive so live user data\ in $PortableDir is NEVER wiped.
    $ZipStage = New-MacDockStage -Purpose ZipStage
    try {
        $ZipStageDir = Join-Path $ZipStage.Path $PortableName
        New-Item -ItemType Directory -Path (Join-Path $ZipStageDir "nilesoft") -Force | Out-Null
        Copy-Item -LiteralPath $RawExe -Destination (Join-Path $ZipStageDir "MacDock.exe") -Force
        Copy-Item -LiteralPath $TaskMgrExe -Destination (Join-Path $ZipStageDir "MacTaskMgr.exe") -Force
        Copy-Item -LiteralPath $ExplorerExe -Destination (Join-Path $ZipStageDir "MacExplorer.exe") -Force
        Copy-Item -LiteralPath $IfeoShimExe -Destination (Join-Path $ZipStageDir "macdock-ifeo-shim.exe") -Force
        Set-Content -LiteralPath (Join-Path $ZipStageDir "portable.flag") -Value "portable=1" -Encoding Ascii
        foreach ($nss in @("shell.nss", "theme.nss", "modify.nss", "archive.nss")) {
            Copy-Item -LiteralPath (Join-Path $Root "nilesoft\$nss") -Destination (Join-Path $ZipStageDir "nilesoft\$nss") -Force
        }
        Copy-Item -LiteralPath (Join-Path $Root "docs\使用说明.md") -Destination (Join-Path $ZipStageDir "使用说明.md") -Force
        Copy-Item -LiteralPath (Join-Path $Root "LICENSE") -Destination (Join-Path $ZipStageDir "LICENSE") -Force

        Copy-Item -LiteralPath (Join-Path $PSScriptRoot "restore-taskbar.cmd") -Destination (Join-Path $ZipStageDir "恢复原生任务栏.cmd") -Force
        $IfeoRegOut = Join-Path $ZipStageDir "恢复原生任务管理器_IFEO.reg"
        $regProc = Start-Process -FilePath (Join-Path $ZipStageDir "MacDock.exe") -WorkingDirectory $ZipStageDir -ArgumentList @("--generate-ifeo-recovery", "`"$IfeoRegOut`"") -WindowStyle Hidden -Wait -PassThru
        if ($null -eq $regProc -or $regProc.ExitCode -ne 0 -or -not (Test-Path -LiteralPath $IfeoRegOut)) { throw "Failed to generate offline IFEO recovery .reg" }

        Compress-Archive -LiteralPath $ZipStageDir -DestinationPath $PortableZip -CompressionLevel Optimal -Force

        # Update decoupled standalone companion folders (dist\MacExplorer & dist\MacTaskMgr)
        New-Item -ItemType Directory -Path $ExplorerDir -Force | Out-Null
        New-Item -ItemType Directory -Path $TaskMgrDir -Force | Out-Null
        Copy-Item -LiteralPath $ExplorerExe -Destination (Join-Path $ExplorerDir "MacExplorer.exe") -Force
        Copy-Item -LiteralPath $TaskMgrExe -Destination (Join-Path $TaskMgrDir "MacTaskMgr.exe") -Force
        Copy-Item -LiteralPath $IfeoShimExe -Destination (Join-Path $TaskMgrDir "macdock-ifeo-shim.exe") -Force

        # Non-destructively sync into $PortableDir (preserving data\ intact!)
        New-Item -ItemType Directory -Path (Join-Path $PortableDir "nilesoft") -Force | Out-Null
        Get-ChildItem -LiteralPath $ZipStageDir -Force | ForEach-Object {
            Copy-Item -LiteralPath $_.FullName -Destination $PortableDir -Recurse -Force
        }
    } finally {
        Remove-MacDockStage -Stage $ZipStage
    }

    Write-Host "[4/5] Building Native Windows Installer ($SetupOut)..." -ForegroundColor Yellow
    cargo build --release --locked -p macdock-setup
    if ($LASTEXITCODE -ne 0) { throw "macdock-setup build failed" }

    $SetupBuilt = Join-Path $TargetDir "release\macdock-setup.exe"
    Copy-Item -LiteralPath $SetupBuilt -Destination $SetupOut -Force

    if (-not $SkipSmokeTest) {
        Write-Host "[5/5] Running portable & payload smoke test..." -ForegroundColor Yellow
        $SmokeStage = New-MacDockStage -Purpose Smoke
        try {
            $SmokeDir = $SmokeStage.Path
            Copy-Item -LiteralPath (Join-Path $PortableDir "MacDock.exe") -Destination $SmokeDir -Force
            Copy-Item -LiteralPath (Join-Path $PortableDir "portable.flag") -Destination $SmokeDir -Force
            $smokeProc = Start-Process -FilePath (Join-Path $SmokeDir "MacDock.exe") -WorkingDirectory $SmokeDir -ArgumentList "--smoke-test" -WindowStyle Hidden -Wait -PassThru
            if ($null -eq $smokeProc -or $smokeProc.ExitCode -ne 0) { throw "MacDock portable smoke-test failed (exit=$($smokeProc.ExitCode))" }
            if (-not (Test-Path -LiteralPath (Join-Path $SmokeDir "data\config.json"))) {
                throw "Portable mode did not write config.json under local data\ directory"
            }
            $shimProc = Start-Process -FilePath (Join-Path $PortableDir "macdock-ifeo-shim.exe") -WorkingDirectory $PortableDir -ArgumentList "--smoke-test" -WindowStyle Hidden -Wait -PassThru
            if ($null -eq $shimProc -or $shimProc.ExitCode -ne 0) { throw "macdock-ifeo-shim smoke-test failed (exit=$($shimProc.ExitCode))" }
            $tmProc = Start-Process -FilePath (Join-Path $PortableDir "MacTaskMgr.exe") -WorkingDirectory $PortableDir -ArgumentList "--smoke-test" -WindowStyle Hidden -Wait -PassThru
            if ($null -eq $tmProc -or $tmProc.ExitCode -ne 0) { throw "MacTaskMgr smoke-test failed (exit=$($tmProc.ExitCode))" }
            $exProc = Start-Process -FilePath (Join-Path $PortableDir "MacExplorer.exe") -WorkingDirectory $PortableDir -ArgumentList "--smoke-test" -WindowStyle Hidden -Wait -PassThru
            if ($null -eq $exProc -or $exProc.ExitCode -ne 0) { throw "MacExplorer smoke-test failed (exit=$($exProc.ExitCode))" }
            Write-Host "      All 4 binaries (MacDock/MacTaskMgr/MacExplorer/IFEO shim) smoke tests & data\config.json verified OK." -ForegroundColor DarkGreen
        } finally {
            Remove-MacDockStage -Stage $SmokeStage
        }
    }

    Write-Host "`n=== Build Complete ===" -ForegroundColor Green
    Get-Item -LiteralPath @($PortableZip, $SetupOut) | Select-Object Name, @{N="SizeMB";E={[math]::Round($_.Length / 1MB, 2)}}, FullName | Format-Table -AutoSize
} finally {
    foreach ($name in $PreviousPayloads.Keys) {
        [Environment]::SetEnvironmentVariable($name, $PreviousPayloads[$name])
    }
    Pop-Location
}
