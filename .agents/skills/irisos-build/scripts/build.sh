#!/usr/bin/env bash
# 从仓库根 irisos.toml 构建 irisOS 镜像。
# 用法：在仓库 nix devShell 里执行
#   bash .agents/skills/irisos-build/scripts/build.sh
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../../../.." && pwd)"
CONFIG="$ROOT/irisos.toml"
EXAMPLE="$ROOT/irisos.example.toml"
RENDER="$ROOT/irisos/render-config.py"
DIST="$ROOT/irisos/dist"
TAG="${TAG:-irisos:dev}"
BASE_IMAGE="${BASE_IMAGE:-}"
SKIP_CARGO="${IRISOS_SKIP_CARGO:-0}"
SKIP_PODMAN="${IRISOS_SKIP_PODMAN:-0}"

# 沙箱镜像（boxes 租户容器）：构建期导出成 docker-archive 烤进镜像，运行时不再
# 访问网络（boxes 默认 allow_image_pull=false，缺镜像时先导入这份归档）。
#
# 镜像名带 tag，同时固定 manifest list digest。digest 的来源（2026-12-17 取自本机
# rootless podman 缓存）：
#   podman image inspect quay.io/fedora/fedora-minimal:42 \
#     --format '{{index .RepoDigests 0}}'
# 要换沙箱镜像：同时设 IRISOS_SANDBOX_IMAGE（镜像名）与 IRISOS_SANDBOX_IMAGE_DIGEST
# （sha256:...），或改这里的常量；并同步 iris-boxes.service 与 irisos.example.toml
# 里的 [boxes].image（必须与归档里打进去的 tag 一致，boxes 才找得到）。
SANDBOX_IMAGE="${IRISOS_SANDBOX_IMAGE:-quay.io/fedora/fedora-minimal:42}"
SANDBOX_IMAGE_DIGEST="${IRISOS_SANDBOX_IMAGE_DIGEST:-sha256:09a2061e2cfb85ac8e7fa7f2234d0ace6ad4f2b7dfdf0f257c90405e4f07577d}"
# 源引用写成 <仓库>@<digest>（skopeo 不接受 tag 与 digest 同时出现在源里），
# 目标归档的 RepoTags 用完整 <仓库>:<tag>。
SANDBOX_SOURCE="${SANDBOX_IMAGE%:*}@$SANDBOX_IMAGE_DIGEST"
SANDBOX_ARCHIVE="$DIST/boxes-image.tar"
SKIP_SANDBOX_IMAGE="${IRISOS_SKIP_SANDBOX_IMAGE:-0}"

die() { printf 'irisos-build: 错误：%s\n' "$*" >&2; exit 1; }
log() { printf '[irisos-build] %s\n' "$*"; }

prepare_sandbox_image() {
    if [ "$SKIP_SANDBOX_IMAGE" = "1" ]; then
        log "IRISOS_SKIP_SANDBOX_IMAGE=1，跳过沙箱镜像归档（Containerfile 的 COPY dist/boxes-image.tar 会失败）"
        return 0
    fi
    if [ -s "$SANDBOX_ARCHIVE" ]; then
        log "复用已有沙箱镜像归档：$SANDBOX_ARCHIVE"
        return 0
    fi
    log "准备沙箱镜像归档 $SANDBOX_ARCHIVE（$SANDBOX_SOURCE → $SANDBOX_IMAGE）"
    tmp="$SANDBOX_ARCHIVE.tmp"
    rm -f "$tmp"
    if command -v skopeo >/dev/null 2>&1; then
        # skopeo 直接由仓库到 docker-archive，不写本地 podman 存储、不需要 root。
        # 源写纯 digest 钉死版本，目标末尾的 :tag 把镜像 tag 写进归档的 RepoTags
        # （只写 digest 源导出的归档 RepoTags 为空，podman load 后 boxes 按
        # IRIS_BOXES__IMAGE 找不到镜像）。
        skopeo copy "docker://$SANDBOX_SOURCE" "docker-archive:$tmp:$SANDBOX_IMAGE" \
            || die "skopeo copy 失败：$SANDBOX_SOURCE（需要网络或本地缓存）"
    elif command -v podman >/dev/null 2>&1; then
        podman pull "$SANDBOX_SOURCE" \
            || die "podman pull 失败：$SANDBOX_SOURCE（需要网络或本地缓存）"
        # 按 digest 拉下来的镜像没有 tag，先打上 IRIS_BOXES__IMAGE 写的名字再导出。
        podman tag "$SANDBOX_SOURCE" "$SANDBOX_IMAGE" \
            || die "podman tag 失败：$SANDBOX_IMAGE"
        podman save --format docker-archive -o "$tmp" "$SANDBOX_IMAGE" \
            || die "podman save 失败：$SANDBOX_IMAGE"
    else
        die "准备沙箱镜像归档需要 skopeo 或 podman（或设 IRISOS_SKIP_SANDBOX_IMAGE=1 跳过）"
    fi
    mv -f "$tmp" "$SANDBOX_ARCHIVE"
    [ -s "$SANDBOX_ARCHIVE" ] || die "沙箱镜像归档为空：$SANDBOX_ARCHIVE"
    log "沙箱镜像归档已就位：$SANDBOX_ARCHIVE（$(du -h "$SANDBOX_ARCHIVE" | cut -f1)）"
}

[ -f "$CONFIG" ] || die "缺少 $CONFIG；先复制 $EXAMPLE 并填入配置"
[ -f "$RENDER" ] || die "缺少配置渲染器 $RENDER"
command -v python3 >/dev/null 2>&1 || die "需要 python3"

log "校验 irisos.toml 并生成无密钥副本"
mkdir -p "$DIST"
python3 "$RENDER" --config "$CONFIG" --strip-secrets "$DIST/irisos.toml"
if grep -qE '^[[:space:]]*api_key[[:space:]]*=' "$DIST/irisos.toml"; then
    die "无密钥副本里仍发现 api_key；检查 irisos.toml 字段"
fi

if [ "$SKIP_CARGO" != "1" ]; then
    command -v cargo >/dev/null 2>&1 || die "需要 cargo；请在仓库的 nix devShell 中运行"
    log "构建五个二进制（cargo build --release --locked）"
    ( cd "$ROOT" && cargo build --release --locked )
fi

for bin in irish khala infer skill boxes; do
    [ -x "$ROOT/target/release/$bin" ] || die "缺少 $ROOT/target/release/$bin（先在 devShell 里构建）"
    install -Dm0755 "$ROOT/target/release/$bin" "$DIST/$bin"
done
log "二进制与配置已就位：$DIST"

prepare_sandbox_image

if [ "$SKIP_PODMAN" = "1" ]; then
    log "IRISOS_SKIP_PODMAN=1，跳过 podman build"
    exit 0
fi

command -v podman >/dev/null 2>&1 || die "需要 podman 才能构建镜像（或设 IRISOS_SKIP_PODMAN=1）"
args=(-f "$ROOT/irisos/Containerfile" -t "$TAG")
if [ -n "$BASE_IMAGE" ]; then
    args+=(--build-arg "BASE_IMAGE=$BASE_IMAGE")
fi
args+=("$ROOT/irisos")
log "构建镜像 $TAG"
podman build "${args[@]}"
log "完成：$TAG"
log "首次启动后运行：sudo /usr/libexec/irisos/provision.sh --api-key-file <key文件>"
