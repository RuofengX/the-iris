# iris-app Windows Release 构建（必须在 Windows 上运行）。
#
# 只产出一个可执行文件：iris-app.exe。infer / boxes / khala 都作为库编进里面，
# 运行时不需要别的 exe。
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
$ErrorActionPreference = 'Stop'

$appDir = Split-Path -Parent $PSScriptRoot

Push-Location $appDir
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
    cargo build --release --locked
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    $exe = Join-Path $appDir 'target\release\iris-app.exe'
    if (-not (Test-Path $exe)) { throw "没找到产物：$exe" }
    $out = Join-Path $appDir 'dist\windows'
    New-Item -ItemType Directory -Force -Path $out | Out-Null
    Copy-Item -Force $exe (Join-Path $out 'iris-app.exe')
    Write-Host "产物：$out"
    Get-ChildItem $out | Select-Object FullName, Length, LastWriteTime
} finally {
    Pop-Location
}
