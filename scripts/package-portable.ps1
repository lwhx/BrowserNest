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
    Copy-Item -Force $GuiExe (Join-Path $OutDir "browsernest.exe")
    Copy-Item -Force $CliExe (Join-Path $OutDir "browsernest-cli.exe")

    # 输出 SHA-256 校验值清单
    $hashes = @(
        Get-FileHash (Join-Path $OutDir "browsernest.exe") -Algorithm SHA256
        Get-FileHash (Join-Path $OutDir "browsernest-cli.exe") -Algorithm SHA256
    ) | ForEach-Object { "$($_.Hash.ToLower())  $(Split-Path -Leaf $_.Path)" }
    Set-Content -Path (Join-Path $OutDir "SHA256SUMS.txt") -Value $hashes -Encoding UTF8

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
