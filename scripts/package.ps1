#Requires -Version 5.1
<#
.SYNOPSIS
    Wacisland 单文件便携版打包脚本。

.DESCRIPTION
    设计前提：极致性能、极低内存占用。本脚本只在构建期工作，全程零运行时开销：
    不注入 UPX、不改 crate-type、不覆盖 RUSTFLAGS/profile，产物字节等同于
    cargo build --release --locked 的 target\release\Wacisland.exe。

    流程：预检 -> (可选)清理本 crate -> release 构建 -> PE/体积校验 -> 备份旧产物
          -> 暂存并原子替换 -> 生成 SHA256/构建清单 -> (可选)zip -> (可选)冒烟与内存采样。

.PARAMETER SkipBuild
    跳过编译，复用 target\release\Wacisland.exe，只做校验与产物整理。

.PARAMETER Clean
    编译前执行 cargo clean -p wacisland（只清本 crate，保留依赖缓存；比全量 cargo clean 快得多）。
    若需彻底重建依赖，手动执行 cargo clean。

.PARAMETER Zip
    额外生成 dist\release\Wacisland-v<ver>-Windows-amd64.zip（单文件 exe 压缩包）。

.PARAMETER SmokeTest
    启动 dist\Wacisland.exe 约 5 秒，检查进程存活且日志新增 GPU 初始化记录，然后强制结束。
    若本机已有实例在运行，新进程会按单实例逻辑立即退出，此时判定为跳过而非失败。

.PARAMETER KeepBackups
    dist\.backup 保留的历史 exe 数量，默认 3；0 表示全部删除；负数表示不清理。

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File scripts\package.ps1

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File scripts\package.ps1 -Clean -Zip -SmokeTest -KeepBackups 5
#>
[CmdletBinding()]
param(
    [switch]$SkipBuild,
    [switch]$Clean,
    [switch]$Zip,
    [switch]$SmokeTest,
    [int]$KeepBackups = 3
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

$ExitPreflight = 2
$ExitBuild     = 3
$ExitVerify    = 4
$ExitPackage   = 5
$ExitSmoke     = 6

# 暂存目录在下方才赋值；trap 需要在任意异常下都能清掉半成品
$script:StageDir = $null

trap {
    if ($script:StageDir -and (Test-Path -LiteralPath $script:StageDir)) {
        Remove-Item -LiteralPath $script:StageDir -Recurse -Force -ErrorAction SilentlyContinue
    }
    Write-Host "    x 未预期错误：$($_.Exception.Message)" -ForegroundColor Red
    exit 1
}

function Write-Step([string]$Text) { Write-Host ''; Write-Host "==> $Text" -ForegroundColor Cyan }
function Write-Detail([string]$Text) { Write-Host "    $Text" }
function Write-Ok([string]$Text) { Write-Host "    $Text" -ForegroundColor Green }
function Write-Note([string]$Text) { Write-Host "    ! $Text" -ForegroundColor Yellow }
function Fail([int]$Code, [string]$Text) {
    if ($script:StageDir -and (Test-Path -LiteralPath $script:StageDir)) {
        Remove-Item -LiteralPath $script:StageDir -Recurse -Force -ErrorAction SilentlyContinue
    }
    Write-Host "    x $Text" -ForegroundColor Red
    exit $Code
}

function Format-Size([long]$Bytes) {
    if ($Bytes -ge 1MB) { return ('{0:N2} MiB' -f ($Bytes / 1MB)) }
    return ('{0:N1} KiB' -f ($Bytes / 1KB))
}

function Get-PeHeader([string]$Path) {
    $stream = [System.IO.File]::Open($Path, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read, [System.IO.FileShare]::ReadWrite)
    try {
        $reader = New-Object System.IO.BinaryReader($stream)
        if ($reader.ReadUInt16() -ne 0x5A4D) { throw 'MZ 头缺失' }
        $stream.Position = 0x3C
        $peOffset = $reader.ReadUInt32()
        $stream.Position = $peOffset
        if ($reader.ReadUInt32() -ne 0x00004550) { throw 'PE 签名缺失' }
        $machine = $reader.ReadUInt16()
        # COFF 头 20 字节后为可选头；Subsystem 位于可选头偏移 68（PE32 与 PE32+ 相同）
        $stream.Position = $peOffset + 4 + 20 + 68
        $subsystem = $reader.ReadUInt16()
        return [pscustomobject]@{ Machine = $machine; Subsystem = $subsystem }
    }
    finally {
        $stream.Dispose()
    }
}

function Get-FileSha256([string]$Path) {
    return (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
}

function Get-MsvcLinkerPath {
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (Test-Path -LiteralPath $vswhere) {
        $install = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath 2>$null
        if ($install) {
            $toolsDir = Join-Path ($install -join '') 'VC\Tools\MSVC'
            if (Test-Path -LiteralPath $toolsDir) {
                $toolset = Get-ChildItem -LiteralPath $toolsDir -Directory | Sort-Object Name -Descending | Select-Object -First 1
                if ($toolset) {
                    $candidate = Join-Path $toolset.FullName 'bin\Hostx64\x64\link.exe'
                    if (Test-Path -LiteralPath $candidate) { return $candidate }
                }
            }
        }
    }
    $cmd = Get-Command link.exe -ErrorAction SilentlyContinue
    if ($cmd) {
        # Git for Windows 自带 GNU link.exe，会抢在 MSVC 之前被解析，必须排除
        if ($cmd.Source -like '*\usr\bin\*') { return $null }
        return $cmd.Source
    }
    return $null
}

$Root = Split-Path -Parent $PSScriptRoot
$CargoTomlPath = Join-Path $Root 'Cargo.toml'
$ManifestPath = Join-Path $Root 'app.manifest'
$TargetExe = Join-Path $Root 'target\release\Wacisland.exe'
$DistDir = Join-Path $Root 'dist'
$DistExe = Join-Path $DistDir 'Wacisland.exe'
$BackupDir = Join-Path $DistDir '.backup'
$ReleaseDir = Join-Path $DistDir 'release'
$StageDir = Join-Path $DistDir '.staging'
$script:StageDir = $StageDir

if (-not (Test-Path -LiteralPath $CargoTomlPath)) {
    Fail $ExitPreflight "当前目录不是 Wacisland 仓库根：$Root"
}

# ---------- 1. 预检 ----------
Write-Step '预检工具链与仓库元数据'

$cargoExe = $null
$cargoCmd = Get-Command cargo -ErrorAction SilentlyContinue
if ($cargoCmd) { $cargoExe = $cargoCmd.Source }
if (-not $cargoExe) {
    $fallback = Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe'
    if (Test-Path -LiteralPath $fallback) { $cargoExe = $fallback }
}
if (-not $cargoExe) {
    Fail $ExitPreflight '未找到 cargo。请安装 Rust 工具链，或把 %USERPROFILE%\.cargo\bin 加入 PATH。'
}
Write-Detail "cargo    : $cargoExe"

$rustcExe = Join-Path (Split-Path -Parent $cargoExe) 'rustc.exe'
if (-not (Test-Path -LiteralPath $rustcExe)) {
    $rustcCmd = Get-Command rustc -ErrorAction SilentlyContinue
    if ($rustcCmd) { $rustcExe = $rustcCmd.Source }
}
if (-not (Test-Path -LiteralPath $rustcExe)) {
    Fail $ExitPreflight '未找到 rustc.exe，Rust 工具链不完整。'
}

$cargoVersion = (& $cargoExe --version) -join ''
$rustcVerbose = (& $rustcExe -vV) -join "`n"
$rustcVersion = [regex]::Match($rustcVerbose, '(?m)^release:\s*(.+)$').Groups[1].Value.Trim()
$hostTriple = [regex]::Match($rustcVerbose, '(?m)^host:\s*(.+)$').Groups[1].Value.Trim()
Write-Detail "rustc    : $rustcVersion ($hostTriple)"

if ($hostTriple -ne 'x86_64-pc-windows-msvc') {
    Fail $ExitPreflight "需要 x86_64-pc-windows-msvc 工具链，当前为 $hostTriple。执行：rustup default stable-x86_64-pc-windows-msvc"
}

$cargoToml = Get-Content -LiteralPath $CargoTomlPath -Raw
$versionMatch = [regex]::Match($cargoToml, '(?m)^version\s*=\s*"([^"]+)"')
if (-not $versionMatch.Success) { Fail $ExitPreflight 'Cargo.toml 中未找到 package.version。' }
$version = $versionMatch.Groups[1].Value
$profileBlock = [regex]::Match($cargoToml, '(?s)\[profile\.release\](.*?)(?=\r?\n\[|\z)').Groups[1].Value.Trim()
Write-Detail "version  : $version"

$manifestVersion = 'unknown'
if (Test-Path -LiteralPath $ManifestPath) {
    $manifestText = Get-Content -LiteralPath $ManifestPath -Raw
    $mv = [regex]::Match($manifestText, 'version="(\d+\.\d+\.\d+(?:\.\d+)?)"')
    if ($mv.Success) { $manifestVersion = $mv.Groups[1].Value }
    if ($manifestVersion -ne 'unknown' -and -not $manifestVersion.StartsWith("$version.")) {
        Write-Note "app.manifest 版本 $manifestVersion 与 Cargo 版本 $version 不一致（仅影响程序集清单，不影响运行）。"
    }
}

$commit = 'unknown'
$dirty = $false
$gitCmd = Get-Command git -ErrorAction SilentlyContinue
if ($gitCmd) {
    $commitOut = & $gitCmd.Source -C $Root rev-parse --short HEAD 2>$null
    if ($LASTEXITCODE -eq 0 -and $commitOut) { $commit = ($commitOut -join '').Trim() }
    $statusOut = & $gitCmd.Source -C $Root status --porcelain 2>$null
    if ($LASTEXITCODE -eq 0 -and $statusOut) { $dirty = $true }
}
Write-Detail "git      : $commit$(if ($dirty) { ' (dirty)' } else { '' })"
if ($dirty) { Write-Note '工作区有未提交改动，产物与任何已发布 tag 不可复现对应。' }

$lockPath = Join-Path $Root 'Cargo.lock'
if (-not (Test-Path -LiteralPath $lockPath)) {
    Fail $ExitPreflight '缺少 Cargo.lock；本脚本强制 --locked 构建，请先提交锁文件。'
}

if (-not $SkipBuild) {
    # MSVC 链接器与 Windows SDK 缺失时，cargo 会在编译 10 分钟后才报 link 错误，
    # 且 Git 自带的 GNU link.exe 会给出难以定位的 "extra operand" 报错，故前置检查。
    $msvcLink = Get-MsvcLinkerPath
    if (-not $msvcLink) {
        Fail $ExitPreflight @'
未检测到 MSVC 链接器（Visual Studio Build Tools 的 C++ 工作负载）。
安装：winget install Microsoft.VisualStudio.2022.BuildTools --override "--quiet --wait --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"
或在已装 VS 的机器上用「Developer PowerShell for VS」运行本脚本。
仅整理已有产物时加 -SkipBuild 可跳过此项。
'@
    }
    $sdkLib = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\Lib'
    if (-not (Test-Path -LiteralPath $sdkLib)) {
        Fail $ExitPreflight "缺少 Windows SDK 库目录：$sdkLib。请在 VS Installer 勾选 Windows 10/11 SDK。"
    }
    Write-Detail "link.exe : $msvcLink"
}

Write-Ok '预检通过'

# ---------- 2. 构建 ----------
$buildSeconds = 0.0
if ($SkipBuild) {
    Write-Step '跳过编译（-SkipBuild）'
    if (-not (Test-Path -LiteralPath $TargetExe)) {
        Fail $ExitVerify "找不到 $TargetExe；去掉 -SkipBuild 重新构建。"
    }
}
else {
    if ($Clean) {
        Write-Step '清理本 crate 构建产物'
        & $cargoExe clean -p wacisland
        if ($LASTEXITCODE -ne 0) { Fail $ExitBuild 'cargo clean -p wacisland 失败。' }
        Write-Ok '已清理 target 中的 wacisland 产物'
    }

    Write-Step '编译 release（--locked，复用 Cargo.toml profile.release 与 .cargo/config.toml 链接参数）'
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    & $cargoExe build --release --locked --bin Wacisland
    $exit = $LASTEXITCODE
    $sw.Stop()
    $buildSeconds = [math]::Round($sw.Elapsed.TotalSeconds, 1)
    if ($exit -ne 0) { Fail $ExitBuild "cargo build 失败（exit $exit）。" }
    Write-Ok "编译完成，用时 ${buildSeconds}s"
}

# ---------- 3. 产物校验 ----------
Write-Step '校验编译产物'

if (-not (Test-Path -LiteralPath $TargetExe)) {
    Fail $ExitVerify "产物不存在：$TargetExe"
}
$targetInfo = Get-Item -LiteralPath $TargetExe
$targetSize = $targetInfo.Length
if ($targetSize -le 0) { Fail $ExitVerify '产物为 0 字节。' }

try { $pe = Get-PeHeader $TargetExe }
catch { Fail $ExitVerify "产物不是有效 PE 文件：$($_.Exception.Message)" }

if ($pe.Machine -ne 0x8664) { Fail $ExitVerify ('架构不是 x64（Machine=0x{0:X4}）。' -f $pe.Machine) }
if ($pe.Subsystem -ne 2) { Fail $ExitVerify ('子系统不是 GUI（Subsystem={0}），窗口会带控制台。' -f $pe.Subsystem) }

if ($targetSize -gt 8MB) {
    Fail $ExitVerify "产物 $(Format-Size $targetSize) 超过 8 MiB 硬上限，疑似 debug 信息未剥离或 profile 被覆盖。"
}
if ($targetSize -gt 2MB) {
    Write-Note "产物 $(Format-Size $targetSize) 超过 2 MiB 参考线（v0.2.0 基线约 0.55 MiB），请确认未引入冗余依赖。"
}

Write-Ok ("PE 校验通过：x64 / GUI / {0}" -f (Format-Size $targetSize))

# ---------- 4. 备份与原子替换 ----------
Write-Step '整理 dist 产物'

foreach ($dir in @($DistDir, $BackupDir, $ReleaseDir)) {
    if (-not (Test-Path -LiteralPath $dir)) { New-Item -ItemType Directory -Path $dir -Force | Out-Null }
}
# 无数据目录兜底：保证便携配置文件与日志目录可写
$logsDir = Join-Path $DistDir 'logs'
if (-not (Test-Path -LiteralPath $logsDir)) { New-Item -ItemType Directory -Path $logsDir -Force | Out-Null }

$newHash = Get-FileSha256 $TargetExe
if (Test-Path -LiteralPath $DistExe) {
    $oldHash = Get-FileSha256 $DistExe
    if ($oldHash -ne $newHash) {
        $oldSize = (Get-Item -LiteralPath $DistExe).Length
        $deltaPct = if ($oldSize -gt 0) { [math]::Round((($targetSize - $oldSize) / $oldSize) * 100, 1) } else { 0 }
        if ($deltaPct -ge 10) {
            Write-Note ("产物体积较上次增长 {0}%（{1} -> {2}）；复核是否新增依赖或内联资源。" -f $deltaPct, (Format-Size $oldSize), (Format-Size $targetSize))
        }
        $stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
        $backupName = "Wacisland-$stamp-$($commit).exe"
        Move-Item -LiteralPath $DistExe -Destination (Join-Path $BackupDir $backupName) -Force
        Write-Detail "旧产物已归档：dist\.backup\$backupName"
    }
    else {
        Write-Detail '产物与 dist 现有 exe 完全一致，跳过备份'
    }
}

if (Test-Path -LiteralPath $StageDir) { Remove-Item -LiteralPath $StageDir -Recurse -Force }
New-Item -ItemType Directory -Path $StageDir -Force | Out-Null
$staged = Join-Path $StageDir 'Wacisland.exe'
Copy-Item -LiteralPath $TargetExe -Destination $staged -Force
if ((Get-FileSha256 $staged) -ne $newHash) { Fail $ExitPackage '暂存副本校验失败（复制过程被篡改或磁盘错误）。' }

# 同卷 rename 覆盖：不会出现半写入的 exe
Move-Item -LiteralPath $staged -Destination $DistExe -Force
Write-Ok "便携产物：dist\Wacisland.exe（$(Format-Size $targetSize)）"

$releaseExeName = 'Wacisland-Windows-amd64.exe'
$releaseExe = Join-Path $ReleaseDir $releaseExeName
Copy-Item -LiteralPath $TargetExe -Destination $releaseExe -Force

# ---------- 5. 发布清单 ----------
$builtAt = Get-Date -Format 'yyyy-MM-dd HH:mm:ss zzz'
$sumLines = @("$newHash  $releaseExeName")

if ($Zip) {
    Write-Step '生成 zip 压缩包'
    $zipName = "Wacisland-v$version-Windows-amd64.zip"
    $zipPath = Join-Path $ReleaseDir $zipName
    if (Test-Path -LiteralPath $zipPath) { Remove-Item -LiteralPath $zipPath -Force }
    $zipStage = Join-Path $StageDir $releaseExeName
    Copy-Item -LiteralPath $TargetExe -Destination $zipStage -Force
    Compress-Archive -LiteralPath $zipStage -DestinationPath $zipPath -CompressionLevel Optimal
    $zipSize = (Get-Item -LiteralPath $zipPath).Length
    if ($zipSize -le 0) { Fail $ExitPackage 'zip 生成失败（0 字节）。' }
    $sumLines += "$(Get-FileSha256 $zipPath)  $zipName"
    Write-Ok "发布压缩包：dist\release\$zipName（$(Format-Size $zipSize)）"
}
else {
    # 本次不产 zip 时移除历史包，避免 release 目录混入与当前 exe 不匹配的旧压缩包
    Get-ChildItem -LiteralPath $ReleaseDir -Filter '*.zip' -File -ErrorAction SilentlyContinue | ForEach-Object {
        Remove-Item -LiteralPath $_.FullName -Force
        Write-Detail "移除过期压缩包：$($_.Name)"
    }
}

$buildInfo = @(
    'Wacisland build manifest',
    "version      : $version",
    "commit       : $commit$(if ($dirty) { ' (dirty working tree)' } else { '' })",
    "built_at     : $builtAt",
    "cargo        : $cargoVersion",
    "rustc        : $rustcVersion ($hostTriple)",
    "artifact     : $releaseExeName",
    "size_bytes   : $targetSize",
    "sha256       : $newHash",
    "build_secs   : $buildSeconds",
    '',
    '[profile.release]',
    $profileBlock
) -join "`r`n"

$utf8NoBom = New-Object System.Text.UTF8Encoding($false)
[System.IO.File]::WriteAllText((Join-Path $ReleaseDir 'BUILD_INFO.txt'), $buildInfo, $utf8NoBom)
[System.IO.File]::WriteAllText((Join-Path $ReleaseDir 'SHA256SUMS.txt'), ($sumLines -join "`r`n") + "`r`n", $utf8NoBom)
Write-Ok '已写入 dist\release\BUILD_INFO.txt 与 SHA256SUMS.txt'

# ---------- 6. 备份清理 ----------
if ($KeepBackups -ge 0) {
    $backups = @(Get-ChildItem -LiteralPath $BackupDir -Filter '*.exe' -File -ErrorAction SilentlyContinue |
        Sort-Object LastWriteTime -Descending)
    if ($backups.Count -gt $KeepBackups) {
        $backups | Select-Object -Skip $KeepBackups | ForEach-Object {
            Remove-Item -LiteralPath $_.FullName -Force
            Write-Detail "清理旧备份：$($_.Name)"
        }
    }
    $kept = @(Get-ChildItem -LiteralPath $BackupDir -Filter '*.exe' -File -ErrorAction SilentlyContinue).Count
    Write-Detail "保留回滚副本：$kept 个（上限 $KeepBackups）"
}

# ---------- 7. 冒烟启动 ----------
if ($SmokeTest) {
    Write-Step '冒烟启动（会影响桌面：短暂出现灵动岛）'
    $logPath = Join-Path $logsDir 'wacisland.log'
    $beforeLen = 0L
    if (Test-Path -LiteralPath $logPath) { $beforeLen = (Get-Item -LiteralPath $logPath).Length }

    $proc = Start-Process -FilePath $DistExe -PassThru
    Start-Sleep -Seconds 5
    $exited = $proc.HasExited

    $newLog = ''
    if (Test-Path -LiteralPath $logPath) {
        $fs = [System.IO.File]::Open($logPath, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read, [System.IO.FileShare]::ReadWrite)
        try {
            if ($fs.Length -gt $beforeLen) {
                $fs.Position = $beforeLen
                $sr = New-Object System.IO.StreamReader($fs, [System.Text.Encoding]::UTF8)
                $newLog = $sr.ReadToEnd()
            }
        }
        finally { $fs.Dispose() }
    }

    if ($exited) {
        if ($newLog -match 'Secondary instance|Exiting secondary instance') {
            Write-Note '检测到已有 Wacisland 实例，新进程按单实例逻辑退出；跳过快照验收。'
        }
        else {
            Fail $ExitSmoke "进程在 5 秒内退出（exit $($proc.ExitCode)）。查看 dist\logs\wacisland.log。"
        }
    }
    else {
        if ($newLog -notmatch 'GPU initialized') {
            Stop-Process -Id $proc.Id -Force
            Fail $ExitSmoke '进程存活但日志中没有 GPU 初始化记录，怀疑渲染管线未启动。'
        }
        # 顺手采样一次内存/CPU：只为把「极低内存占用」变成可回归的数字，不介入运行时
        $proc.Refresh()
        $privBytes = $proc.PrivateMemorySize64
        $wsBytes = $proc.WorkingSet64
        $cpuMs = [math]::Round($proc.TotalProcessorTime.TotalMilliseconds, 0)
        Stop-Process -Id $proc.Id -Force
        Write-Ok ("冒烟通过：GPU 初始化成功；私有 {0} / 工作集 {1} / CPU {2} ms（含启动峰值）" -f (Format-Size $privBytes), (Format-Size $wsBytes), $cpuMs)
        if ($privBytes -gt 12MB) {
            Write-Note '私有工作集高于 12 MiB 参考线（v0.1.0 基线 6.57 MiB），检查是否引入常驻大缓冲。'
        }
    }
}

# ---------- 8. 清理暂存 ----------
if (Test-Path -LiteralPath $StageDir) {
    Remove-Item -LiteralPath $StageDir -Recurse -Force
}

# ---------- 9. 摘要 ----------
Write-Step '完成'
Write-Host ("    dist\Wacisland.exe                          {0}" -f (Format-Size (Get-Item -LiteralPath $DistExe).Length))
Write-Host ("    dist\release\{0}   {1}" -f $releaseExeName, (Format-Size (Get-Item -LiteralPath $releaseExe).Length))
Write-Host ("    sha256 = $newHash")
Write-Host '    运行时数据：dist\wacisland.json、dist\logs\wacisland.log（与 exe 同目录，便携存放）'
Write-Host ''
exit 0
