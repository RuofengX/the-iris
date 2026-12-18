#!/usr/bin/env bash
# 构建 iris-app 的 WSL2 后端 rootfs：iris-app/dist/iris-wsl-rootfs.tar
#
# 在仓库根的 nix devShell 里运行（需要 cargo、podman 或 skopeo）：
#   bash iris-app/scripts/build-wsl-rootfs.sh
#
# 产物：
#   iris-app/dist/iris-wsl-rootfs.tar  → 随 Windows 应用分发，首次连接时被 wsl --import
#
# 环境变量：
#   IRIS_APP_SKIP_CARGO=1          复用已有 target/release 二进制
#   IRIS_APP_SKIP_SANDBOX_IMAGE=1  复用已有沙箱镜像归档
#   IRIS_APP_SKIP_PODMAN=1         只准备构建上下文，不 podman build/export
#   IRIS_APP_ROOTFS_TAG=...        rootfs 镜像 tag（默认 localhost/iris-wsl-rootfs:dev）
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
APP_DIR="$(cd "$HERE/.." && pwd)"
ROOT="$(cd "$APP_DIR/.." && pwd)"
DIST="$APP_DIR/dist"
CONTEXT="$DIST/wsl-context"
TAG="${IRIS_APP_ROOTFS_TAG:-localhost/iris-wsl-rootfs:dev}"
TARBALL="$DIST/iris-wsl-rootfs.tar"

# 沙箱镜像归档：与 irisOS 同一份固定 digest 的 fedora-minimal。
# 源引用写成仓库@digest（skopeo 不接受 tag 与 digest 同时出现），目标归档的
# RepoTags 用完整 仓库:tag（boxes 默认 IRIS_BOXES__IMAGE 就是这个名字）。
SANDBOX_IMAGE="${IRIS_APP_SANDBOX_IMAGE:-quay.io/fedora/fedora-minimal:42}"
SANDBOX_IMAGE_DIGEST="${IRIS_APP_SANDBOX_IMAGE_DIGEST:-sha256:09a2061e2cfb85ac8e7fa7f2234d0ace6ad4f2b7dfdf0f257c90405e4f07577d}"
SANDBOX_SOURCE="${SANDBOX_IMAGE%:*}@$SANDBOX_IMAGE_DIGEST"
SANDBOX_ARCHIVE="$DIST/boxes-image.tar"

die() { printf 'iris-app-build: 错误：%s\n' "$*" >&2; exit 1; }
log() { printf '[iris-app-build] %s\n' "$*"; }

prepare_sandbox_image() {
    if [ "${IRIS_APP_SKIP_SANDBOX_IMAGE:-0}" = "1" ]; then
        [ -s "$SANDBOX_ARCHIVE" ] || die "IRIS_APP_SKIP_SANDBOX_IMAGE=1 但缺少 $SANDBOX_ARCHIVE"
        log "复用已有沙箱镜像归档：$SANDBOX_ARCHIVE"
        return 0
    fi
    if [ -s "$SANDBOX_ARCHIVE" ]; then
        log "复用已有沙箱镜像归档：$SANDBOX_ARCHIVE"
        return 0
    fi
    log "准备沙箱镜像归档 $SANDBOX_ARCHIVE"
    tmp="$SANDBOX_ARCHIVE.tmp"
    rm -f "$tmp"
    if command -v skopeo >/dev/null 2>&1; then
        skopeo copy "docker://$SANDBOX_SOURCE" "docker-archive:$tmp:$SANDBOX_IMAGE" \
            || die "skopeo copy 失败：$SANDBOX_SOURCE"
    elif command -v podman >/dev/null 2>&1; then
        podman pull "$SANDBOX_SOURCE" || die "podman pull 失败：$SANDBOX_SOURCE"
        podman tag "$SANDBOX_SOURCE" "$SANDBOX_IMAGE" || die "podman tag 失败"
        podman save --format docker-archive -o "$tmp" "$SANDBOX_IMAGE" || die "podman save 失败"
    else
        die "需要 skopeo 或 podman（或设 IRIS_APP_SKIP_SANDBOX_IMAGE=1）"
    fi
    mv -f "$tmp" "$SANDBOX_ARCHIVE"
    [ -s "$SANDBOX_ARCHIVE" ] || die "沙箱镜像归档为空：$SANDBOX_ARCHIVE"
}

if [ "${IRIS_APP_SKIP_CARGO:-0}" != "1" ]; then
    command -v cargo >/dev/null 2>&1 || die "需要 cargo；请在仓库的 nix devShell 中运行"
    log "构建后端二进制（infer / boxes / khala，cargo build --release --locked）"
    ( cd "$ROOT" && cargo build --release --locked --bin infer --bin boxes --bin khala )
fi

for bin in infer boxes khala; do
    [ -x "$ROOT/target/release/$bin" ] || die "缺少 $ROOT/target/release/$bin（先在 devShell 里构建）"
done

log "准备构建上下文 $CONTEXT"
rm -rf "$CONTEXT"
mkdir -p "$CONTEXT/binaries" "$CONTEXT/wsl"
for bin in infer boxes khala; do
    install -Dm0755 "$ROOT/target/release/$bin" "$CONTEXT/binaries/$bin"
done
install -Dm0755 "$APP_DIR/wsl/iris-stack.sh" "$CONTEXT/wsl/iris-stack.sh"

prepare_sandbox_image
cp "$SANDBOX_ARCHIVE" "$CONTEXT/boxes-image.tar"

if [ "${IRIS_APP_SKIP_PODMAN:-0}" = "1" ]; then
    log "IRIS_APP_SKIP_PODMAN=1，跳过 podman build/export"
    exit 0
fi

command -v podman >/dev/null 2>&1 || die "需要 podman 才能构建 rootfs（或设 IRIS_APP_SKIP_PODMAN=1）"
log "构建 rootfs 镜像 $TAG"
podman build -f "$APP_DIR/wsl/Containerfile" -t "$TAG" "$CONTEXT"

log "导出 rootfs tar：$TARBALL"
podman rm -f iris-wsl-export >/dev/null 2>&1 || true
podman create --name iris-wsl-export "$TAG" /bin/true >/dev/null
podman export iris-wsl-export > "$TARBALL.tmp"
[ -s "$TARBALL.tmp" ] || die "导出的 rootfs 为空"
mv -f "$TARBALL.tmp" "$TARBALL"
podman rm -f iris-wsl-export >/dev/null 2>&1 || true
log "完成：$TARBALL（$(du -h "$TARBALL" | cut -f1)）"
log "Windows 分发时把 iris-app.exe 与 iris-wsl-rootfs.tar 放在同一目录（或设 IRIS_APP_ROOTFS）"
