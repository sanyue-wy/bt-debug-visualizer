#Requires -Version 5.1
<#
.SYNOPSIS
    bt-debug-visualizer 一键启动 / 一键停止。

.DESCRIPTION
    自动完成：编译后端 -> 编译前端 -> 首次运行准备配置目录 -> 后台启动 bt-debugd ->
    等待 runtime.json 就绪 -> 打印并打开带一次性 token 的 URL。

    不带参数运行时是“切换”语义：后端没运行就启动，正在运行就停止。

.PARAMETER Action
    start | stop | restart | status | open | logs | toggle（默认 toggle）

.PARAMETER Com
    连接真实 SPP 串口，例如 -Com COM5。给出后不再使用 --sim。

.PARAMETER Ble
    连接 BLE 透传模组（DX-BT24 等），参数为设备名或 MAC，例如
    -Ble 48:87:2D:C0:BE:E0。给出后不再使用 --sim，且默认型号为 BT24。

.PARAMETER Model
    参数表型号，默认 HC-05；指定 -Ble 时默认 BT24。

.PARAMETER Real
    不使用模拟固件，也不自动连链路；启动后在界面里手动连接。

.PARAMETER Business
    业务类型，可多个：-Business car,gyro

.PARAMETER ConfigDir
    配置目录，默认 %LOCALAPPDATA%\bt-debug-visualizer\config。

.PARAMETER NoBuild
    跳过编译，直接使用已有 exe / dist。

.PARAMETER NoBrowser
    不自动打开浏览器。

.PARAMETER Force
    配合 restart 强制结束无响应的进程；配合 start 强制重建前端。

.EXAMPLE
    .\app.ps1 start -Com COM5

.EXAMPLE
    .\app.ps1 start -Ble 48:87:2D:C0:BE:E0

.EXAMPLE
    .\app.ps1 start -NoBuild -Port 8791 -NoBrowser
#>
[CmdletBinding()]
param(
    [Parameter(Position = 0)]
    [ValidateSet('start', 'stop', 'restart', 'status', 'open', 'logs', 'toggle')]
    [string]$Action = 'toggle',

    [string]$Com,
    [string]$Ble,
    [string]$Model = 'HC-05',
    [string[]]$Business = @('car'),
    [string]$ConfigDir,
    [int]$Port = 0,

    [switch]$Real,
    [switch]$Release,
    [switch]$NoBuild,
    [switch]$NoBrowser,
    [switch]$Force,

    [int]$TailLines = 40
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

if ($Com -and $Ble) {
    throw ' -Com 与 -Ble 只能选一个：SPP 串口和 BLE 模组是两条不同的链路。'
}
# -Ble 默认按 DX-BT24 的参数表启动；显式给了 -Model 时以调用者为准。
if ($Ble -and -not $PSBoundParameters.ContainsKey('Model')) {
    $Model = 'BT24'
}

# 交互式控制台保持系统编码（中文正常显示）；被重定向/管道捕获时统一输出 UTF-8。
if ([Console]::IsOutputRedirected) {
    try { [Console]::OutputEncoding = [System.Text.Encoding]::UTF8 } catch { }
}

# ---------------------------------------------------------------- paths

$Root = $PSScriptRoot
if (-not $Root) { $Root = Split-Path -Parent $MyInvocation.MyCommand.Path }

$AppDir = Join-Path $env:LOCALAPPDATA 'bt-debug-visualizer'
$RuntimePath = Join-Path $AppDir 'runtime.json'
$LogDir = Join-Path $AppDir 'logs'
$BackendDir = Join-Path $Root 'backend'
$FrontendDir = Join-Path $Root 'frontend'
$DistDir = Join-Path $FrontendDir 'dist'
$SampleDir = Join-Path $Root 'config.sample'

$ProfileName = if ($Release) { 'release' } else { 'debug' }
$ExePath = Join-Path $BackendDir (Join-Path "target\$ProfileName" 'bt-debugd.exe')

# ---------------------------------------------------------------- helpers

function Write-Step([string]$Message) {
    Write-Host "[*] $Message" -ForegroundColor Cyan
}

function Write-Ok([string]$Message) {
    Write-Host "[OK] $Message" -ForegroundColor Green
}

function Write-Warn2([string]$Message) {
    Write-Host "[!] $Message" -ForegroundColor Yellow
}

function Write-Err([string]$Message) {
    Write-Host "[X] $Message" -ForegroundColor Red
}

function Get-RuntimeInfo {
    if (-not (Test-Path -LiteralPath $RuntimePath)) { return $null }
    try {
        return (Get-Content -LiteralPath $RuntimePath -Raw -Encoding UTF8 | ConvertFrom-Json)
    } catch {
        return $null
    }
}

function Get-LiveRuntime {
    $rt = Get-RuntimeInfo
    if (-not $rt) { return $null }
    $proc = Get-Process -Id $rt.pid -ErrorAction SilentlyContinue
    if (-not $proc) { return $null }
    return $rt
}

function Test-Health($RuntimeInfo) {
    if (-not $RuntimeInfo) { return $false }
    try {
        $url = "http://127.0.0.1:$($RuntimeInfo.port)/health?token=$($RuntimeInfo.token)"
        $response = Invoke-WebRequest -Uri $url -UseBasicParsing -TimeoutSec 3
        return ($response.StatusCode -eq 200)
    } catch {
        return $false
    }
}

function Get-Url($RuntimeInfo) {
    return "http://127.0.0.1:$($RuntimeInfo.port)/?token=$($RuntimeInfo.token)"
}

function Open-Url($RuntimeInfo) {
    $url = Get-Url $RuntimeInfo
    Write-Host ""
    Write-Host "  打开界面：$url" -ForegroundColor White
    Write-Host ""
    if (-not $NoBrowser) {
        try { Start-Process $url | Out-Null } catch { Write-Warn2 "无法自动打开浏览器，请手动复制上面的 URL" }
    }
}

function ConvertTo-ArgLine([string[]]$Items) {
    $parts = foreach ($item in $Items) {
        if ($item -match '[\s"]') { '"' + ($item -replace '"', '\"') + '"' } else { $item }
    }
    return ($parts -join ' ')
}

function Get-Tool([string]$Name) {
    $cmd = Get-Command $Name -ErrorAction SilentlyContinue
    if (-not $cmd) { return $null }
    return $cmd.Source
}

# ---------------------------------------------------------------- build

function Test-FrontendStale {
    $index = Join-Path $DistDir 'index.html'
    if (-not (Test-Path -LiteralPath $index)) { return $true }
    if ($Force) { return $true }

    $built = (Get-Item -LiteralPath $index).LastWriteTimeUtc
    $inputs = @()
    $srcDir = Join-Path $FrontendDir 'src'
    if (Test-Path -LiteralPath $srcDir) {
        $inputs += Get-ChildItem -LiteralPath $srcDir -Recurse -File
    }
    foreach ($name in @('package.json', 'vite.config.ts', 'index.html', 'tsconfig.json')) {
        $p = Join-Path $FrontendDir $name
        if (Test-Path -LiteralPath $p) { $inputs += Get-Item -LiteralPath $p }
    }
    foreach ($file in $inputs) {
        if ($file.LastWriteTimeUtc -gt $built) { return $true }
    }
    return $false
}

function Invoke-FrontendBuild {
    $pnpm = Get-Tool 'pnpm'
    if (-not $pnpm) {
        if (Test-Path -LiteralPath (Join-Path $DistDir 'index.html')) {
            Write-Warn2 '未找到 pnpm，沿用已有的 frontend/dist'
            return
        }
        throw '未找到 pnpm，且 frontend/dist 不存在。请先安装 pnpm 或手动构建前端。'
    }

    if (-not (Test-Path -LiteralPath (Join-Path $FrontendDir 'node_modules'))) {
        Write-Step 'pnpm install（首次运行，可能需要几分钟）'
        Push-Location $FrontendDir
        try { & $pnpm install } finally { Pop-Location }
        if ($LASTEXITCODE -ne 0) { throw "pnpm install 失败（退出码 $LASTEXITCODE）" }
    }

    Write-Step 'pnpm build（vue-tsc + vite）'
    Push-Location $FrontendDir
    try { & $pnpm build } finally { Pop-Location }
    if ($LASTEXITCODE -ne 0) { throw "pnpm build 失败（退出码 $LASTEXITCODE）" }
}

function Invoke-Build {
    $cargo = Get-Tool 'cargo'
    if (-not $cargo) { throw '未找到 cargo。请安装 Rust（https://rustup.rs）并确保在 PATH 中。' }

    Write-Step "cargo build -p bt-debugd ($ProfileName)"
    $cargoArgs = @('build', '-p', 'bt-debugd')
    if ($Release) { $cargoArgs += '--release' }
    Push-Location $BackendDir
    try { & $cargo @cargoArgs } finally { Pop-Location }
    if ($LASTEXITCODE -ne 0) { throw "cargo build 失败（退出码 $LASTEXITCODE）" }

    if (Test-FrontendStale) {
        Invoke-FrontendBuild
    } else {
        Write-Ok 'frontend/dist 已是最新，跳过 pnpm build（需要重建请加 -Force）'
    }
}

function Resolve-Exe {
    if (Test-Path -LiteralPath $ExePath) { return $ExePath }
    $other = if ($Release) { 'debug' } else { 'release' }
    $alt = Join-Path $BackendDir (Join-Path "target\$other" 'bt-debugd.exe')
    if (Test-Path -LiteralPath $alt) {
        Write-Warn2 "未找到 $ProfileName 构建，改用已有 $other 构建"
        return $alt
    }
    throw '找不到 bt-debugd.exe，请先运行 .\app.ps1 start（会自动编译）。'
}

# ---------------------------------------------------------------- config

function Initialize-ConfigDir {
    $dir = $ConfigDir
    if (-not $dir) { $dir = Join-Path $AppDir 'config' }
    $dir = [System.IO.Path]::GetFullPath($dir)

    if (-not (Test-Path -LiteralPath $dir)) {
        New-Item -ItemType Directory -Path $dir -Force | Out-Null
    }
    $hasPdef = Test-Path -LiteralPath (Join-Path $dir 'pdef')
    if (-not $hasPdef -and (Test-Path -LiteralPath $SampleDir)) {
        Write-Step "初始化配置目录：$dir  <-  config.sample"
        Copy-Item -Path (Join-Path $SampleDir '*') -Destination $dir -Recurse -Force
    }
    return $dir
}

# ---------------------------------------------------------------- start / stop

function Start-Backend {
    $live = Get-LiveRuntime
    if ($live) {
        Write-Warn2 "后端已在运行：pid=$($live.pid) port=$($live.port)"
        Open-Url $live
        return 0
    }

    if (-not $NoBuild) { Invoke-Build }
    $exe = Resolve-Exe
    $cfg = Initialize-ConfigDir

    New-Item -ItemType Directory -Path $LogDir -Force | Out-Null
    $outLog = Join-Path $LogDir 'daemon.out.log'
    $errLog = Join-Path $LogDir 'daemon.err.log'

    $arguments = @(
        'serve',
        '--model', $Model,
        '--config-dir', $cfg,
        '--dist', $DistDir,
        '--port', "$Port",
        '--no-open'
    )
    if ($Ble) {
        $arguments += @('--ble', $Ble)
    } elseif ($Com) {
        $arguments += @('--com', $Com)
    } elseif (-not $Real) {
        $arguments += '--sim'
    }
    foreach ($b in $Business) {
        if ($b) { $arguments += @('--business', $b) }
    }

    $previous = Get-RuntimeInfo
    $previousPid = 0
    if ($previous) { $previousPid = [int]$previous.pid }

    # 通过一个 .cmd 包装器启动：Start-Process 走 ShellExecute，cmd 拥有独立的隐藏控制台，
    # 所以启动器窗口关闭不会带走后端；stdout/stderr 由 cmd 重定向到日志文件。
    # （若直接 Start-Process -RedirectStandardOutput，子进程会挂到当前控制台，
    #   控制台一关后端就被 CTRL_CLOSE 杀掉。）
    $wrapper = Join-Path $LogDir 'daemon-start.cmd'
    $commandLine = '"{0}" {1} > "{2}" 2> "{3}"' -f $exe, (ConvertTo-ArgLine $arguments), $outLog, $errLog
    Set-Content -LiteralPath $wrapper -Encoding Default -Value @(
        '@echo off',
        'rem Generated by app.ps1 - keeps bt-debugd in its own hidden console.',
        $commandLine
    )

    Write-Step "启动 bt-debugd（$(if ($Ble) { "BLE=$Ble" } elseif ($Com) { "COM=$Com" } elseif ($Real) { '真实链路/手动连接' } else { '模拟固件' })）"
    Start-Process -FilePath $wrapper -WindowStyle Hidden | Out-Null

    Write-Step '等待后端就绪…'
    $startedAt = Get-Date
    $deadline = $startedAt.AddSeconds(30)
    $runtime = $null
    while ((Get-Date) -lt $deadline) {
        Start-Sleep -Milliseconds 250
        $candidate = Get-RuntimeInfo
        if ($candidate -and [int]$candidate.pid -ne $previousPid) {
            $runtime = $candidate
            if (Test-Health $runtime) { break }
        }
        # 进程根本没起来就别干等 30 秒
        if (-not (Get-Process -Name 'bt-debugd' -ErrorAction SilentlyContinue)) {
            if (((Get-Date) - $startedAt).TotalSeconds -gt 8) { break }
        }
    }

    if (-not $runtime -or -not (Test-Health $runtime)) {
        Write-Err '后端未能在 30 秒内就绪，控制台日志如下：'
        Show-LogTail
        return 1
    }

    Write-Ok "后端已启动：pid=$($runtime.pid) port=$($runtime.port) version=$($runtime.version)"
    Write-Host "    配置目录：$cfg" -ForegroundColor DarkGray
    Write-Host "    控制台日志：$outLog" -ForegroundColor DarkGray
    Open-Url $runtime
    return 0
}

function Stop-Backend {
    $runtime = Get-LiveRuntime
    if (-not $runtime) {
        if (Test-Path -LiteralPath $RuntimePath) {
            Remove-Item -LiteralPath $RuntimePath -Force -ErrorAction SilentlyContinue
        }
        Write-Warn2 '后端未在运行'
        return 3
    }

    Write-Step "停止后端：pid=$($runtime.pid) port=$($runtime.port)"
    $exe = $null
    try { $exe = Resolve-Exe } catch { $exe = $null }
    if ($exe) {
        & $exe stop | Out-Null
    }

    $deadline = (Get-Date).AddSeconds(15)
    while ((Get-Date) -lt $deadline) {
        if (-not (Get-Process -Id $runtime.pid -ErrorAction SilentlyContinue)) { break }
        Start-Sleep -Milliseconds 200
    }

    if (Get-Process -Id $runtime.pid -ErrorAction SilentlyContinue) {
        if ($Force) {
            Write-Warn2 "强制结束进程 $($runtime.pid)"
            Stop-Process -Id $runtime.pid -Force -ErrorAction SilentlyContinue
            Start-Sleep -Milliseconds 500
        } else {
            Write-Err "进程 $($runtime.pid) 未退出；可加 -Force 强制结束"
            return 1
        }
    }

    if (Test-Path -LiteralPath $RuntimePath) {
        Remove-Item -LiteralPath $RuntimePath -Force -ErrorAction SilentlyContinue
    }
    Write-Ok '后端已停止'
    return 0
}

function Get-LaunchMode {
    # runtime.json 只记录 mock 标志，模拟固件与真串口区分不出来，这里回看启动包装器。
    $wrapper = Join-Path $LogDir 'daemon-start.cmd'
    if (Test-Path -LiteralPath $wrapper) {
        $text = Get-Content -LiteralPath $wrapper -Raw -ErrorAction SilentlyContinue
        if ($text) {
            if ($text -match '--ble\s+"?([^\s"]+)') { return "BLE $($Matches[1])" }
            if ($text -match '--com\s+"?([^\s"]+)') { return "SPP $($Matches[1])" }
            if ($text -match '--mock-file') { return 'mock-file' }
            if ($text -match '--sim') { return 'sim (模拟固件)' }
            return 'real link (手动连接)'
        }
    }
    $rt = Get-RuntimeInfo
    if ($rt -and $rt.mock) { return 'mock-file' }
    return 'unknown'
}

function Show-Status {
    $runtime = Get-LiveRuntime
    if (-not $runtime) {
        Write-Warn2 '后端未在运行'
        return 3
    }
    $health = if (Test-Health $runtime) { 'ok' } else { 'unreachable' }
    Write-Host "pid      : $($runtime.pid)"
    Write-Host "port     : $($runtime.port)"
    Write-Host "version  : $($runtime.version)"
    Write-Host "mode     : $(Get-LaunchMode)"
    Write-Host "health   : $health"
    Write-Host "url      : $(Get-Url $runtime)"
    return 0
}

function Show-LogTail {
    $found = $false
    foreach ($name in @('daemon.out.log', 'daemon.err.log')) {
        $path = Join-Path $LogDir $name
        if (Test-Path -LiteralPath $path) {
            $found = $true
            Write-Host "--- $path ---" -ForegroundColor DarkGray
            # 后端按 UTF-8 写日志；tracing 还会带 ANSI 颜色码，显示前去掉。
            $ansi = [char]27 + '\[[0-9;]*m'
            Get-Content -LiteralPath $path -Tail $TailLines -Encoding UTF8 -ErrorAction SilentlyContinue |
                ForEach-Object { Write-Host ($_ -replace $ansi, '') }
        }
    }
    if (-not $found) { Write-Warn2 "还没有控制台日志（$LogDir）" }
}

function Open-Browser {
    $runtime = Get-LiveRuntime
    if (-not $runtime) {
        Write-Err '后端未在运行，先执行 .\app.ps1 start'
        return 3
    }
    Open-Url $runtime
    return 0
}

# ---------------------------------------------------------------- dispatch

$exitCode = 0
try {
    switch ($Action) {
        'start'   { $exitCode = Start-Backend }
        'stop'    { $exitCode = Stop-Backend }
        'restart' {
            [void](Stop-Backend)
            $exitCode = Start-Backend
        }
        'status'  { $exitCode = Show-Status }
        'open'    { $exitCode = Open-Browser }
        'logs'    { Show-LogTail; $exitCode = 0 }
        'toggle'  {
            if (Get-LiveRuntime) {
                $exitCode = Stop-Backend
            } else {
                $exitCode = Start-Backend
            }
        }
    }
} catch {
    Write-Err $_.Exception.Message
    $exitCode = 1
}

exit $exitCode
