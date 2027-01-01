function New-MacDockStage {
    param([Parameter(Mandatory)][ValidateSet("ZipStage", "Smoke", "HotSmoke")][string]$Purpose)

    $parent = (Resolve-Path -LiteralPath ([IO.Path]::GetTempPath()) -ErrorAction Stop).ProviderPath
    $name = "MacDock_{0}_{1:N}" -f $Purpose, [guid]::NewGuid()
    # Refuse to reuse an existing directory, even if its name happens to match.
    $dir = New-Item -ItemType Directory -Path (Join-Path $parent $name) -ErrorAction Stop
    return [pscustomobject]@{ Parent = $parent; Name = $name; Path = $dir.FullName }
}

function Remove-MacDockStage {
    param([Parameter(Mandatory)]$Stage)

    if ($null -eq $Stage -or [string]::IsNullOrWhiteSpace($Stage.Path)) { return }
    if (-not (Test-Path -LiteralPath $Stage.Path)) { return }
    $parent = (Resolve-Path -LiteralPath ([IO.Path]::GetTempPath()) -ErrorAction Stop).ProviderPath
    $resolved = (Resolve-Path -LiteralPath $Stage.Path -ErrorAction Stop).ProviderPath
    $expected = [IO.Path]::GetFullPath((Join-Path $parent $Stage.Name))
    $dir = Get-Item -LiteralPath $Stage.Path -Force -ErrorAction Stop
    if ($Stage.Name -cnotmatch '^MacDock_(ZipStage|Smoke|HotSmoke)_[0-9a-f]{32}$' -or
        $Stage.Parent -ne $parent -or $Stage.Path -ne $expected -or $resolved -ne $expected -or
        -not $dir.PSIsContainer -or ($dir.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw "Refusing to remove unexpected staging directory: $resolved"
    }
    Remove-Item -LiteralPath $resolved -Recurse -Force -ErrorAction Stop
}
