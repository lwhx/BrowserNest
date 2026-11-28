<#
.SYNOPSIS
    BrowserNest 一键绿色便携打包与用户 PATH 注册脚本。

.DESCRIPTION
    1. 自动构建前端与 Release 版 browsernest.exe、browsernest-cli.exe；
    2. 将两份可执行文件打包输出到目标便携目录（默认 .\release-bundle）；
    3. 可选将便携目录注册到当前用户 PATH（方便任意终端与 AI Skill 直接执行 browsernest-cli），
       并在桌面创建 BrowserNest 主程序快捷方式。

.EXAMPLE
    .\scripts\package-portable.ps1 -OutDir "E:\Apps\BrowserNest" -AddToPath -CreateDesktopShortcut
#>
param(
    [string]$OutDir = "",
    [switch]$SkipBuild,
    [switch]$AddToPath,
    [switch]$CreateDesktopShortcut
)

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent $PSScriptRoot
if ([string]::IsNullOrWhiteSpace($OutDir)) {
    $OutDir = Join-Path $RepoRoot "release-bundle"
}

Push-Location $RepoRoot
try {
    if (-not $SkipBuild) {
        Write-Host "== 1. 构建前端静态资源..." -ForegroundColor Cyan
        npm run build
        if ($LASTEXITCODE -ne 0) { throw "前端构建失败" }

        Write-Host "== 2. 构建 Release 版 browsernest.exe 与 browsernest-cli.exe..." -ForegroundColor Cyan
        cargo build --release --workspace
        if ($LASTEXITCODE -ne 0) { throw "Rust Release 编译失败" }
    }

    $GuiExe = Join-Path $RepoRoot "target\release\browsernest.exe"
    $CliExe = Join-Path $RepoRoot "target\release\browsernest-cli.exe"
    if (-not (Test-Path $GuiExe) -or -not (Test-Path $CliExe)) {
        throw "未找到 Release 编译产物，请先去掉 -SkipBuild 重新执行。"
    }

    New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
    $resolvedOutDir = (Resolve-Path $OutDir).Path.TrimEnd('\')

    # Bug 15：部署前检查目标目录中无运行中主程序/CLI，避免覆盖失败留下混合版本
    $running = Get-Process -Name "browsernest", "browsernest-cli" -ErrorAction SilentlyContinue | Where-Object {
        try {
            $p = $_.Path
            $p -and $p.StartsWith($resolvedOutDir + '\', [System.StringComparison]::OrdinalIgnoreCase)
        } catch {
            $false
        }
    }
    if ($running) {
        throw "检测到目标目录 $resolvedOutDir 中仍有运行中的 browsernest/browsernest-cli 进程，请先退出后再升级，避免产生混合版本。"
    }

    # 两阶段暂存与失败自动回滚替换（绝不触碰目标目录中的 data\）
    $stageDir = Join-Path $resolvedOutDir ".upgrade-staging-$([guid]::NewGuid().ToString('N'))"
    $backupDir = Join-Path $resolvedOutDir ".upgrade-backup-$([guid]::NewGuid().ToString('N'))"
    New-Item -ItemType Directory -Force -Path $stageDir | Out-Null
    $dstGui = Join-Path $resolvedOutDir "browsernest.exe"
    $dstCli = Join-Path $resolvedOutDir "browsernest-cli.exe"
    $movedOldGui = $false
    $movedOldCli = $false

    try {
        $stgGui = Join-Path $stageDir "browsernest.exe"
        $stgCli = Join-Path $stageDir "browsernest-cli.exe"
        Copy-Item -Force $GuiExe $stgGui
        Copy-Item -Force $CliExe $stgCli

        # 校验暂存文件 SHA-256 与构建源一致
        if ((Get-FileHash $GuiExe -Algorithm SHA256).Hash -ne (Get-FileHash $stgGui -Algorithm SHA256).Hash) {
            throw "暂存校验失败：browsernest.exe 哈希不一致"
        }
        if ((Get-FileHash $CliExe -Algorithm SHA256).Hash -ne (Get-FileHash $stgCli -Algorithm SHA256).Hash) {
            throw "暂存校验失败：browsernest-cli.exe 哈希不一致"
        }

        New-Item -ItemType Directory -Force -Path $backupDir | Out-Null
        if (Test-Path $dstGui) {
            Move-Item -Force $dstGui (Join-Path $backupDir "browsernest.exe")
            $movedOldGui = $true
        }
        if (Test-Path $dstCli) {
            Move-Item -Force $dstCli (Join-Path $backupDir "browsernest-cli.exe")
            $movedOldCli = $true
        }

        Move-Item -Force $stgGui $dstGui
        Move-Item -Force $stgCli $dstCli

        # 全部替换成功后清理暂存与回滚备份
        Remove-Item -Recurse -Force $stageDir -ErrorAction SilentlyContinue
        Remove-Item -Recurse -Force $backupDir -ErrorAction SilentlyContinue
    } catch {
        Write-Warning "升级替换过程中发生错误，正在自动回滚至原版本：$($_.Exception.Message)"
        $rollbackOk = $true
        if ($movedOldGui -and (Test-Path (Join-Path $backupDir "browsernest.exe"))) {
            try {
                if (Test-Path $dstGui) { Remove-Item -Force $dstGui -ErrorAction Stop }
                Move-Item -Force (Join-Path $backupDir "browsernest.exe") $dstGui -ErrorAction Stop
            } catch {
                $rollbackOk = $false
                Write-Warning "回滚 browsernest.exe 失败，已保留备份目录：$backupDir"
            }
        }
        if ($movedOldCli -and (Test-Path (Join-Path $backupDir "browsernest-cli.exe"))) {
            try {
                if (Test-Path $dstCli) { Remove-Item -Force $dstCli -ErrorAction Stop }
                Move-Item -Force (Join-Path $backupDir "browsernest-cli.exe") $dstCli -ErrorAction Stop
            } catch {
                $rollbackOk = $false
                Write-Warning "回滚 browsernest-cli.exe 失败，已保留备份目录：$backupDir"
            }
        }
        Remove-Item -Recurse -Force $stageDir -ErrorAction SilentlyContinue
        if ($rollbackOk) {
            Remove-Item -Recurse -Force $backupDir -ErrorAction SilentlyContinue
        }
        throw
    }

    # 输出 SHA-256 校验值清单
    $hashes = @(
        Get-FileHash $dstGui -Algorithm SHA256
        Get-FileHash $dstCli -Algorithm SHA256
    ) | ForEach-Object { "$($_.Hash.ToLower())  $(Split-Path -Leaf $_.Path)" }
    Set-Content -Path (Join-Path $resolvedOutDir "SHA256SUMS.txt") -Value $hashes -Encoding UTF8

    if ($AddToPath) {
        $resolvedOut = (Resolve-Path $OutDir).Path.TrimEnd('\')
        $curUserPath = [Environment]::GetEnvironmentVariable("Path", "User")
        $entries = @()
        if ($curUserPath) {
            $entries = $curUserPath -split ';' | Where-Object { -not [string]::IsNullOrWhiteSpace($_) }
        }
        $exists = $entries | Where-Object { $_.TrimEnd('\').ToLowerInvariant() -eq $resolvedOut.ToLowerInvariant() }
        if (-not $exists) {
            $newPath = ($entries + $resolvedOut) -join ';'
            [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
            Write-Host "== 已将 $resolvedOut 加入当前用户 PATH（新开的终端/AI 立即生效）" -ForegroundColor Green
        } else {
            Write-Host "== $resolvedOut 已在当前用户 PATH 中，跳过重复添加。" -ForegroundColor Yellow
        }
    }

    if ($CreateDesktopShortcut) {
        $desktop = [Environment]::GetFolderPath("Desktop")
        $lnk = Join-Path $desktop "BrowserNest.lnk"
        $ws = New-Object -ComObject WScript.Shell
        $sc = $ws.CreateShortcut($lnk)
        $sc.TargetPath = (Join-Path (Resolve-Path $OutDir).Path "browsernest.exe")
        $sc.WorkingDirectory = (Resolve-Path $OutDir).Path
        $sc.Description = "BrowserNest - 非 C 盘独立 Brave 环境管理器"
        $sc.Save()
        Write-Host "== 已创建桌面快捷方式：$lnk" -ForegroundColor Green
    }

    Write-Host "`n打包完成！产物目录：$OutDir" -ForegroundColor Green
    Get-ChildItem $OutDir | Select-Object Name,Length,LastWriteTime | Format-Table -AutoSize
} finally {
    Pop-Location
}
