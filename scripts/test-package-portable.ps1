<#
.SYNOPSIS
    便携打包事务语义回归测试（仅使用合成夹具，不执行真实构建）。

.DESCRIPTION
    在一次性临时目录中伪造 browsernest.exe / browsernest-cli.exe / SHA256SUMS.txt 三个
    受管文件，驱动真实的 scripts/package-portable.ps1，断言：
      - 文件被 Windows 占用时升级失败并整体回滚，不留下新旧混合版本；
      - 升级成功后版本对与 SHA256SUMS.txt 一致；
      - 模拟“替换了一半”被中断后，-Recover 精确恢复到升级前状态；
      - -Rollback 显式回滚到上一版本对，升级前不存在的文件回滚后仍不存在；
      - 目标目录中的 data\ 兄弟目录在整个过程中不被触碰。

.EXAMPLE
    .\scripts\test-package-portable.ps1
#>
$ErrorActionPreference = 'Stop'
$package = Join-Path $PSScriptRoot 'package-portable.ps1'
$root = Join-Path ([IO.Path]::GetTempPath()) "BrowserNest fixture $([guid]::NewGuid())"
$out = Join-Path $root 'portable'
$release = Join-Path $root 'target\release'
$originalTarget = $env:CARGO_TARGET_DIR
$env:CARGO_TARGET_DIR = Split-Path -Parent $release
$gui = Join-Path $out 'browsernest.exe'
$cli = Join-Path $out 'browsernest-cli.exe'
$sums = Join-Path $out 'SHA256SUMS.txt'
$pending = Join-Path $out '.browsernest-upgrade'
$previous = Join-Path $out '.browsernest-previous'

function Get-Hash([string]$Path) {
    (Get-FileHash -LiteralPath $Path).Hash.ToLowerInvariant()
}

function Assert-Hash([string]$Path, [string]$Expected) {
    if ((Get-Hash $Path) -ne $Expected) { throw "Unexpected hash for $Path." }
}

function Assert-Absent([string]$Path) {
    if (Test-Path -LiteralPath $Path) { throw "Expected $Path to be absent." }
}

function Set-Release([string]$Version) {
    [IO.File]::WriteAllText((Join-Path $release 'browsernest.exe'), "$Version GUI")
    [IO.File]::WriteAllText((Join-Path $release 'browsernest-cli.exe'), "$Version CLI")
}

try {
    [void][IO.Directory]::CreateDirectory($release)
    $data = [IO.Directory]::CreateDirectory((Join-Path $out 'data')).FullName
    $sentinel = Join-Path $data 'browsernest.sqlite3'
    [IO.File]::WriteAllText($sentinel, 'user data')
    $dataHash = Get-Hash $sentinel
    [IO.File]::WriteAllText($cli, 'old CLI with GUI missing')
    $oldCliHash = Get-Hash $cli
    Set-Release 'v1'

    $lockedCli = [IO.File]::Open($cli, 'Open', 'Read', 'Read')
    try {
        $failure = $null
        try { & $package -OutDir $out -SkipBuild } catch { $failure = $_ }
        if (-not $failure) { throw 'Expected the CLI replacement to fail on its Windows file lock.' }
        if ($failure.Exception.Message -notmatch 'Replace' -and $failure.Exception.Message -notmatch 'ID ') {
            throw "Expected the CLI replacement to fail on its Windows file lock. Got: $failure"
        }
        Assert-Absent $gui
        Assert-Hash $cli $oldCliHash
        Assert-Absent $pending
        Assert-Absent $sums
    } finally { $lockedCli.Dispose() }
    Write-Host 'A blocked second replacement rolls back the first replacement.'

    & $package -OutDir $out -SkipBuild
    $v1GuiHash = Get-Hash (Join-Path $release 'browsernest.exe')
    $v1CliHash = Get-Hash (Join-Path $release 'browsernest-cli.exe')
    Assert-Hash $gui $v1GuiHash
    Assert-Hash $cli $v1CliHash
    $v1SumsHash = Get-Hash $sums
    $actualSums = @(Get-Content -LiteralPath $sums)
    if ($actualSums.Count -ne 2 -or $actualSums[0] -ne "$v1GuiHash  browsernest.exe" -or
        $actualSums[1] -ne "$v1CliHash  browsernest-cli.exe") { throw 'Invalid portable checksum manifest.' }

    # Simulate an interruption after replacing the first executable of the next upgrade.
    Set-Release 'v2'
    & $package -OutDir $out -SkipBuild
    [IO.Directory]::Move($previous, $pending)
    Copy-Item -LiteralPath (Join-Path $pending 'before\browsernest-cli.exe') -Destination $cli -Force
    Copy-Item -LiteralPath (Join-Path $pending 'before\SHA256SUMS.txt') -Destination $sums -Force
    & $package -OutDir $out -Recover
    Assert-Hash $gui $v1GuiHash
    Assert-Hash $cli $v1CliHash
    Assert-Hash $sums $v1SumsHash
    Assert-Absent $pending
    & $package -OutDir $out -Recover
    Write-Host 'Replaying recovery restores the exact pre-upgrade pair and checksum manifest.'

    Remove-Item -LiteralPath $gui, $sums
    & $package -OutDir $out -SkipBuild
    & $package -OutDir $out -Rollback
    Assert-Absent $gui
    Assert-Hash $cli $v1CliHash
    Assert-Absent $sums
    Assert-Hash $sentinel $dataHash
    Assert-Absent $pending
    Write-Host 'Explicit rollback restores the original missing file and preserves sibling data.'
} finally {
    $env:CARGO_TARGET_DIR = $originalTarget
    Remove-Item -LiteralPath $root -Recurse -Force
}
