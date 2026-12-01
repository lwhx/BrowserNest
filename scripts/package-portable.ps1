<#
.SYNOPSIS
    BrowserNest 便携打包与事务化升级脚本。

.DESCRIPTION
    构建阶段（-SkipBuild 可跳过）：
      1. npm run build（前端静态资源）
      2. cargo build --release -p browsernest-cli（先于 GUI）
      3. cargo build --release -p browsernest（Tauri GUI）
    部署阶段（事务化，目标目录中的 data\ 永不被触碰）：
      - 以“版本对”方式同时替换 browsernest.exe 与 browsernest-cli.exe，
        并同步维护 SHA256SUMS.txt；
      - 替换前先把当前文件快照写入 .browsernest-pregrade\journal.json（记录每个文件的
        升级前/升级后 SHA-256），再逐个文件原子替换；
      - 任何一步失败都按快照回滚，绝不留下新旧混合版本；
      - 进程被中断后再次执行或显式 -Recover，都会依据快照确定性地恢复到升级前状态；
      - -Rollback 显式回到上一版本对；若升级前某个文件不存在，回滚后它仍不存在。

.PARAMETER OutDir
    便携目录，默认 .\release-bundle。

.PARAMETER SkipBuild
    跳过构建，直接使用 Cargo target\release 下已有产物。

.PARAMETER AddToPath
    将便携目录加入当前用户 PATH。

.PARAMETER CreateDesktopShortcut
    在桌面创建 BrowserNest 主程序快捷方式。

.PARAMETER Recover
    不构建、不部署，仅依据快照完成被中断的升级（恢复到升级前状态）。

.PARAMETER Rollback
    显式回滚到上一版本对。

.EXAMPLE
    .\scripts\package-portable.ps1 -OutDir "E:\Apps\BrowserNest" -AddToPath -CreateDesktopShortcut

.EXAMPLE
    .\scripts\package-portable.ps1 -OutDir "E:\Apps\BrowserNest" -Recover

.EXAMPLE
    .\scripts\package-portable.ps1 -OutDir "E:\Apps\BrowserNest" -Rollback
#>
[CmdletBinding(DefaultParameterSetName = 'Deploy')]
param(
    [string]$OutDir = '',
    [Parameter(ParameterSetName = 'Deploy')][switch]$SkipBuild,
    [Parameter(ParameterSetName = 'Deploy')][switch]$AddToPath,
    [Parameter(ParameterSetName = 'Deploy')][switch]$CreateDesktopShortcut,
    [Parameter(Mandatory, ParameterSetName = 'Recover')][switch]$Recover,
    [Parameter(Mandatory, ParameterSetName = 'Rollback')][switch]$Rollback
)

$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path -Parent $PSScriptRoot
if (-not $OutDir) { $OutDir = Join-Path $repoRoot 'release-bundle' }

$guiName = 'browsernest.exe'
$cliName = 'browsernest-cli.exe'
$sumsName = 'SHA256SUMS.txt'
$pairNames = @($guiName, $cliName)
$managedNames = @($guiName, $cliName, $sumsName)
$stageDirName = '.browsernest-stage'
$pendingDirName = '.browsernest-upgrade'
$previousDirName = '.browsernest-previous'
$retiredDirName = '.browsernest-retired'
$lockName = '.browsernest-upgrade.lock'

# ------------------------------------------------------------------ 基础工具

function Get-FileSha([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) { return $null }
    $item = Get-Item -LiteralPath $Path -Force
    if ($item.PSIsContainer -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw "Expected a regular file at $Path."
    }
    (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
}

function Write-DurableText([string]$Path, [string]$Text) {
    $file = [IO.File]::Open($Path, 'Create', 'Write', 'None')
    try {
        $bytes = [Text.Encoding]::UTF8.GetBytes($Text)
        $file.Write($bytes, 0, $bytes.Length)
        $file.Flush($true)
    } finally { $file.Dispose() }
}

function Copy-Verified([string]$Source, [string]$Destination, [string]$Sha) {
    $input = [IO.File]::OpenRead($Source)
    try {
        $output = [IO.File]::Open($Destination, 'Create', 'Write', 'None')
        try {
            $input.CopyTo($output)
            $output.Flush($true)
        } finally { $output.Dispose() }
    } finally { $input.Dispose() }
    if ((Get-FileSha $Destination) -ne $Sha) { throw "SHA-256 verification failed for $Destination." }
}

function Remove-Workspace([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) { return }
    $item = Get-Item -LiteralPath $Path -Force
    if (-not $item.PSIsContainer -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw "Expected a regular directory at $Path."
    }
    [IO.Directory]::Delete($Path, $true)
}

function Assert-Closed([string]$Directory) {
    $prefix = $Directory.TrimEnd('\') + '\'
    $running = Get-Process -Name 'browsernest', 'browsernest-cli' -ErrorAction SilentlyContinue | Where-Object {
        try { $_.Path -and $_.Path.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase) }
        catch { $false }
    }
    if ($running) {
        throw "请先退出 $Directory 中正在运行的 browsernest / browsernest-cli 进程，再更换程序文件。"
    }
}

# ------------------------------------------------------------------ 快照（journal）

function New-UpgradeSnapshot([string]$ReleaseDir, [string]$StageDir, [string]$Destination) {
    $beforeDir = [IO.Directory]::CreateDirectory((Join-Path $StageDir 'before')).FullName
    $afterDir = [IO.Directory]::CreateDirectory((Join-Path $StageDir 'after')).FullName
    $before = [ordered]@{}
    $after = [ordered]@{}
    foreach ($name in $managedNames) {
        $installed = Join-Path $Destination $name
        $sha = Get-FileSha $installed
        $before[$name] = $sha
        if ($null -ne $sha) { Copy-Verified $installed (Join-Path $beforeDir $name) $sha }
    }
    foreach ($name in $pairNames) {
        $source = Join-Path $ReleaseDir $name
        $sha = Get-FileSha $source
        if ($null -eq $sha) { throw "缺少构建产物 $source，请去掉 -SkipBuild 重新构建。" }
        $after[$name] = $sha
        Copy-Verified $source (Join-Path $afterDir $name) $sha
    }
    $manifest = foreach ($name in $pairNames) { "$($after[$name])  $name" }
    $manifestPath = Join-Path $afterDir $sumsName
    Write-DurableText $manifestPath (($manifest -join "`r`n") + "`r`n")
    $after[$sumsName] = Get-FileSha $manifestPath
    $journal = [ordered]@{
        version = 1
        created = (Get-Date).ToUniversalTime().ToString('o')
        before  = $before
        after   = $after
    }
    Write-DurableText (Join-Path $StageDir 'journal.json') ($journal | ConvertTo-Json -Depth 5)
}

function Read-UpgradeSnapshot([string]$Workspace) {
    $journalPath = Join-Path $Workspace 'journal.json'
    if (-not (Test-Path -LiteralPath $journalPath)) { throw "快照缺少 journal.json：$Workspace" }
    $journal = Get-Content -LiteralPath $journalPath -Raw | ConvertFrom-Json
    if ($journal.version -ne 1) { throw "未知的快照版本：$($journal.version)" }
    foreach ($side in @('before', 'after')) {
        foreach ($name in $managedNames) {
            $property = $journal.$side.PSObject.Properties[$name]
            if ($null -eq $property) { throw "快照缺少 $side/$name 记录。" }
            $value = $property.Value
            if ($null -eq $value) {
                if ($side -eq 'after') { throw "快照缺少 $side/$name 记录。" }
                continue
            }
            if ($value -notmatch '^[a-f0-9]{64}$') { throw "快照中 $side/$name 的哈希非法。" }
        }
    }
    $journal
}

function Assert-SnapshotConsistent([string]$Workspace, $Journal, [string]$Desired) {
    $copyDir = Join-Path $Workspace $Desired
    foreach ($name in $managedNames) {
        $expected = $Journal.$Desired.$name
        $copyPath = Join-Path $copyDir $name
        if ($null -eq $expected) {
            if (Test-Path -LiteralPath $copyPath) { throw "快照 $copyPath 与记录不一致。" }
            continue
        }
        if ((Get-FileSha $copyPath) -ne $expected) { throw "快照校验失败：$copyPath" }
    }
}

function Assert-Installable([string]$Destination, $Journal) {
    foreach ($name in $managedNames) {
        $current = Get-FileSha (Join-Path $Destination $name)
        $before = $Journal.before.$name
        $after = $Journal.after.$name
        if ($current -ne $before -and $current -ne $after) {
            throw "$(Join-Path $Destination $name) 内容既不是升级前版本也不是升级后版本，拒绝覆盖。"
        }
    }
}

function Set-InstalledSnapshot([string]$Destination, [string]$Workspace, $Journal, [string]$Desired) {
    Assert-SnapshotConsistent $Workspace $Journal $Desired
    $swap = Join-Path $Workspace 'swap.tmp'
    foreach ($name in $managedNames) {
        $target = Join-Path $Destination $name
        $expected = $Journal.$Desired.$name
        $current = Get-FileSha $target
        if ($current -eq $expected) { continue }
        if ($null -eq $expected) {
            if (Test-Path -LiteralPath $target) { [IO.File]::Delete($target) }
            continue
        }
        if (Test-Path -LiteralPath $swap) { [IO.File]::Delete($swap) }
        Copy-Verified (Join-Path (Join-Path $Workspace $Desired) $name) $swap $expected
        if ($null -eq $current) { [IO.File]::Move($swap, $target) }
        else { [IO.File]::Replace($swap, $target, [NullString]::Value) }
    }
    foreach ($name in $managedNames) {
        if ((Get-FileSha (Join-Path $Destination $name)) -ne $Journal.$Desired.$name) {
            throw "写入后校验失败：$name"
        }
    }
}

# ------------------------------------------------------------------ 主流程

Push-Location $repoRoot
try {
    $destination = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutDir)
    [void][IO.Directory]::CreateDirectory($destination)
    $stage = Join-Path $destination $stageDirName
    $pending = Join-Path $destination $pendingDirName
    $previous = Join-Path $destination $previousDirName
    $retired = Join-Path $destination $retiredDirName

    $lock = $null
    try {
        try {
            $lock = [IO.File]::Open((Join-Path $destination $lockName), 'OpenOrCreate', 'ReadWrite', 'None')
        } catch {
            throw "无法锁定 $destination，可能有另一个升级正在进行。$($_.Exception.Message)"
        }
        Assert-Closed $destination

        Remove-Workspace $stage

        # 1. 存在未竟事务：先恢复到升级前状态
        if (Test-Path -LiteralPath $pending) {
            $journal = Read-UpgradeSnapshot $pending
            Assert-Installable $destination $journal
            Set-InstalledSnapshot $destination $pending $journal 'before'
            Remove-Workspace $retired
            Remove-Workspace $previous
            [IO.Directory]::Move($pending, $previous)
            Write-Host '已恢复被中断的升级，目标目录回到升级前版本。'
        }

        if ($Recover) {
            Write-Host '没有需要恢复的升级事务。'
            return
        }

        if ($Rollback) {
            if (-not (Test-Path -LiteralPath $previous)) {
                throw '没有可回滚的上一版本（首次安装后不存在上一版本）。'
            }
            $journal = Read-UpgradeSnapshot $previous
            Assert-Installable $destination $journal
            Set-InstalledSnapshot $destination $previous $journal 'before'
            Write-Host '已回滚到上一版本对。'
            return
        }

        # 2. 构建
        if (-not $SkipBuild) {
            Write-Host '== 构建 Release 产物（先 CLI 后 GUI）...'
            npm run build:windows
            if ($LASTEXITCODE -ne 0) { throw 'BrowserNest Release 构建失败。' }
        }
        $metadata = cargo metadata --locked --no-deps --format-version 1 | ConvertFrom-Json
        if ($LASTEXITCODE -ne 0 -or -not $metadata.target_directory) { throw '无法解析 Cargo target 目录。' }
        $releaseDir = Join-Path $metadata.target_directory 'release'

        # 3. 生成快照并原子替换
        New-UpgradeSnapshot $releaseDir $stage $destination
        Assert-Closed $destination
        Remove-Workspace $pending
        [IO.Directory]::Move($stage, $pending)
        $journal = Read-UpgradeSnapshot $pending
        try {
            Set-InstalledSnapshot $destination $pending $journal 'after'
            if (Test-Path -LiteralPath $previous) { [IO.Directory]::Move($previous, $retired) }
            [IO.Directory]::Move($pending, $previous)
            Remove-Workspace (Join-Path $previous 'after')
            Remove-Workspace $retired
        } catch {
            $failure = $_
            try {
                $rollbackJournal = Read-UpgradeSnapshot $pending
                Set-InstalledSnapshot $destination $pending $rollbackJournal 'before'
                Remove-Workspace $pending
                Remove-Workspace $retired
            } catch {
                throw "升级失败：$($failure.Exception.Message)；自动回滚也失败：$($_.Exception.Message)。请在 $destination 执行 -Recover。"
            }
            throw $failure
        }

        # 4. 可选：用户 PATH / 桌面快捷方式
        if ($AddToPath) {
            $entries = @([Environment]::GetEnvironmentVariable('Path', 'User') -split ';' | Where-Object { $_.Trim() })
            if (-not ($entries | Where-Object { $_.TrimEnd('\') -eq $destination.TrimEnd('\') })) {
                [Environment]::SetEnvironmentVariable('Path', (($entries + $destination) -join ';'), 'User')
                Write-Host "== 已将 $destination 加入当前用户 PATH。"
            }
        }
        if ($CreateDesktopShortcut) {
            $desktop = [Environment]::GetFolderPath('Desktop')
            $shell = New-Object -ComObject WScript.Shell
            $shortcut = $shell.CreateShortcut((Join-Path $desktop 'BrowserNest.lnk'))
            $shortcut.TargetPath = Join-Path $destination $guiName
            $shortcut.WorkingDirectory = $destination
            $shortcut.Description = 'BrowserNest - 非 C 盘独立 Brave 环境管理器'
            $shortcut.Save()
            Write-Host "== 已创建桌面快捷方式。"
        }

        Write-Host "便携打包完成：$destination"
        Get-ChildItem -LiteralPath $destination -Force | Where-Object { $_.Name -notlike '.*' } |
            Select-Object Name, Length | Format-Table -AutoSize
    } finally {
        if ($lock) { $lock.Dispose() }
    }
} finally {
    Pop-Location
}
