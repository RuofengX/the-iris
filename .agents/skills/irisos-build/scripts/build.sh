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

die() { printf 'irisos-build: 错误：%s\n' "$*" >&2; exit 1; }
log() { printf '[irisos-build] %s\n' "$*"; }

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
