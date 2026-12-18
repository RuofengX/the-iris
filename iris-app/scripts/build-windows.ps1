# iris-app Windows Release 构建（必须在 Windows 上运行）。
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
#   iris-app/dist/windows/iris-wsl-rootfs.tar（可选；已用 build-wsl-rootfs.sh 生成）
#   iris-app/dist/windows/iris-wsl-backend.tar.gz（可选；WSL2 一键部署向导用）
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
    $rootfs = Join-Path $appDir 'dist\iris-wsl-rootfs.tar'
    if (Test-Path $rootfs) {
        Copy-Item -Force $rootfs (Join-Path $out 'iris-wsl-rootfs.tar')
        Write-Host "已复制 WSL rootfs：$(Join-Path $out 'iris-wsl-rootfs.tar')"
    } else {
        Write-Host "没有找到 $rootfs；先在 Linux/WSL 里用 iris-app/scripts/build-wsl-rootfs.sh 生成，再手动放到 exe 同目录"
    }
    $backend = Join-Path $appDir 'dist\iris-wsl-backend.tar.gz'
    if (Test-Path $backend) {
        Copy-Item -Force $backend (Join-Path $out 'iris-wsl-backend.tar.gz')
        Write-Host "已复制后端套件：$(Join-Path $out 'iris-wsl-backend.tar.gz')"
    } else {
        Write-Host "没有找到 $backend；WSL2 一键部署向导会改为联网下载（见设置里的后端套件地址）"
    }
    Write-Host "产物：$out"
    Get-ChildItem $out | Select-Object FullName, Length, LastWriteTime
} finally {
    Pop-Location
}
