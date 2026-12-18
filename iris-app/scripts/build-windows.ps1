# iris-app Windows Release 构建（必须在 Windows 上运行）。
#
# 产出四样：桌面端 iris-app.exe，以及本机原生后端 infer.exe / boxes.exe / khala.exe
# （和 iris-app 放在同一目录，应用启动时按「同目录 → PATH → IRIS_APP_BIN_DIR」找它们）。
#
# 要求：
#   - Rust 稳定版 1.100 或更新（MSVC 工具链：rustup default stable-msvc）
#   - Visual Studio 2022 Build Tools/Community 的「使用 C++ 的桌面开发」工作负载
#   - CMake 在 PATH 里
#
# 为什么用 MSVC：GPUI 的 Windows 后端与窗口清单绑定 Windows SDK；不要用 GNU 工具链。
# 用法（在仓库任意目录）：
#   powershell -ExecutionPolicy Bypass -File iris-app/scripts/build-windows.ps1
# 产物：
#   iris-app/dist/windows/iris-app.exe
#   iris-app/dist/windows/infer.exe、boxes.exe、khala.exe（本机原生后端）
$ErrorActionPreference = 'Stop'

$appDir = Split-Path -Parent $PSScriptRoot
$rootDir = Split-Path -Parent $appDir

function Test-Rust([string]$dir) {
    Push-Location $dir
    try {
        $version = (& rustc --version) -replace '^rustc\s+([0-9.]+).*$', '$1'
        Write-Host "rustc: $(& rustc --version)"
        $parts = $version.Split('.')
        if ([int]$parts[0] -lt 1 -or ([int]$parts[0] -eq 1 -and [int]$parts[1] -lt 100)) {
            throw "需要 Rust 1.100 或更新的稳定版（当前 $version）；GPUI Kit 1.0 使用 str::trim_prefix"
        }
        $toolchain = (& rustup show active-toolchain) 2>$null
        if ($toolchain -and $toolchain -notmatch 'msvc') {
            throw "当前 Rust 工具链不是 MSVC（$toolchain）；请执行 rustup default stable-msvc"
        }
    } finally {
        Pop-Location
    }
}

$out = Join-Path $appDir 'dist\windows'
New-Item -ItemType Directory -Force -Path $out | Out-Null

# 1. 桌面端。
Push-Location $appDir
try {
    Test-Rust $appDir
    cargo build --release --locked
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    $exe = Join-Path $appDir 'target\release\iris-app.exe'
    if (-not (Test-Path $exe)) { throw "没找到产物：$exe" }
    Copy-Item -Force $exe (Join-Path $out 'iris-app.exe')
} finally {
    Pop-Location
}

# 2. 本机原生后端（仓库根工作区）。找不到或编译失败不拦桌面端构建：应用启动后
#    会在连接状态里明确报「找不到原生后端程序」。
Push-Location $rootDir
try {
    $built = $true
    foreach ($crate in @('infer', 'boxes', 'khala')) {
        cargo build --release --target x86_64-pc-windows-msvc -p $crate
        if ($LASTEXITCODE -ne 0) { $built = $false; break }
    }
    if ($built) {
        foreach ($crate in @('infer', 'boxes', 'khala')) {
            $bin = Join-Path $rootDir "target\x86_64-pc-windows-msvc\release\$crate.exe"
            if (Test-Path $bin) {
                Copy-Item -Force $bin (Join-Path $out "$crate.exe")
            } else {
                Write-Warning "没找到 $bin"
            }
        }
    } else {
        Write-Warning "本机原生后端（infer / boxes / khala）没编译成功；iris-app.exe 仍可用，但连接时会报「找不到原生后端程序」。"
    }
} finally {
    Pop-Location
}

Write-Host "产物：$out"
Get-ChildItem $out | Select-Object FullName, Length, LastWriteTime
