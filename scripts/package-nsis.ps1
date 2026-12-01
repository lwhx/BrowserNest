<#
.SYNOPSIS
    BrowserNest NSIS 安装包构建脚本（仅 current user 安装模式，无需管理员权限）。

.DESCRIPTION
    1. npm run build（前端静态资源）
    2. cargo build --release -p browsernest-cli（先于 GUI）
    3. cargo build --release -p browsernest（Tauri GUI）
    4. 以 src-tauri\tauri.nsis.conf.json 为基准合并出实际打包配置：
       - 把 browsernest-cli.exe 作为与主程序同级的文件随包安装
         （核心按 <exe 目录>\browsernest-cli.exe 定位 CLI，按 <exe 目录>\data 定位本体数据）；
       - installMode 固定 currentUser：安装到 %LOCALAPPDATA%\BrowserNest，
         不需要管理员权限且目录可写。
       CLI 资源路径按 cargo metadata 解析出的 target 目录计算，因此改写 CARGO_TARGET_DIR 时依然正确。
    5. tauri bundle --bundles nsis --ci --no-sign（不签名），并输出 SHA256SUMS.txt。

    产物位于 <cargo target>\release\bundle\nsis\。

.PARAMETER SkipBuild
    跳过 1~3 步，直接使用已有产物打包。

.EXAMPLE
    .\scripts\package-nsis.ps1
#>
param(
    [switch]$SkipBuild
)

$ErrorActionPreference = 'Stop'

function Write-DurableText([string]$Path, [string]$Text) {
    $file = [IO.File]::Open($Path, 'Create', 'Write', 'None')
    try {
        $bytes = [Text.Encoding]::UTF8.GetBytes($Text)
        $file.Write($bytes, 0, $bytes.Length)
        $file.Flush($true)
    } finally { $file.Dispose() }
}

$repoRoot = Split-Path -Parent $PSScriptRoot
$baseConfig = Join-Path $repoRoot 'src-tauri\tauri.nsis.conf.json'
Push-Location $repoRoot
try {
    if (-not $SkipBuild) {
        Write-Host '== 构建 Release 产物（先 CLI 后 GUI）...'
        npm run build:windows
        if ($LASTEXITCODE -ne 0) { throw 'BrowserNest Release 构建失败。' }
    }

    $metadata = cargo metadata --locked --no-deps --format-version 1 | ConvertFrom-Json
    if ($LASTEXITCODE -ne 0 -or -not $metadata.target_directory) { throw '无法解析 Cargo target 目录。' }
    $releaseDir = Join-Path $metadata.target_directory 'release'
    $cliExe = Join-Path $releaseDir 'browsernest-cli.exe'
    $guiExe = Join-Path $releaseDir 'browsernest.exe'
    foreach ($path in @($guiExe, $cliExe)) {
        if (-not (Test-Path -LiteralPath $path -PathType Leaf)) { throw "缺少构建产物 $path，请去掉 -SkipBuild 重新构建。" }
    }

    # 以仓库内的 NSIS 叠加配置为基准，注入解析后的 CLI 资源路径
    $config = Get-Content -LiteralPath $baseConfig -Raw | ConvertFrom-Json
    if ($config.bundle.windows.nsis.installMode -ne 'currentUser') {
        throw 'NSIS 叠加配置的 installMode 必须是 currentUser（Program Files 不可写，data\ 会创建失败）。'
    }
    $config.bundle | Add-Member -NotePropertyName resources -NotePropertyValue @{ $cliExe = 'browsernest-cli.exe' } -Force
    $overlayPath = Join-Path $repoRoot 'src-tauri\tauri.nsis.generated.json'
    Write-DurableText $overlayPath (($config | ConvertTo-Json -Depth 8) + "`r`n")
    try {
        Write-Host '== 生成 NSIS 安装包（currentUser，--no-sign）...'
        npm run tauri -- bundle --config $overlayPath --bundles nsis --ci --no-sign
        if ($LASTEXITCODE -ne 0) { throw 'NSIS 打包失败。' }
    } finally {
        Remove-Item -LiteralPath $overlayPath -Force -ErrorAction SilentlyContinue
    }

    $bundleDir = Join-Path $releaseDir 'bundle\nsis'
    $installer = Get-ChildItem -LiteralPath $bundleDir -Filter '*-setup.exe' -ErrorAction SilentlyContinue |
        Sort-Object LastWriteTimeUtc -Descending | Select-Object -First 1
    if (-not $installer) { throw "未在 $bundleDir 找到 *-setup.exe 安装包。" }

    $manifest = @(
        "$((Get-FileHash -LiteralPath $guiExe -Algorithm SHA256).Hash.ToLowerInvariant())  browsernest.exe"
        "$((Get-FileHash -LiteralPath $cliExe -Algorithm SHA256).Hash.ToLowerInvariant())  browsernest-cli.exe"
        "$((Get-FileHash -LiteralPath $installer.FullName -Algorithm SHA256).Hash.ToLowerInvariant())  $($installer.Name)"
    )
    Set-Content -LiteralPath (Join-Path $bundleDir 'SHA256SUMS.txt') -Value $manifest -Encoding UTF8

    Write-Host "NSIS 安装包生成完成：$($installer.FullName)"
    Write-Host '安装模式：currentUser（%LOCALAPPDATA%\BrowserNest，无需管理员权限）'
    Get-ChildItem -LiteralPath $bundleDir | Select-Object Name, Length | Format-Table -AutoSize
} finally {
    Pop-Location
}
