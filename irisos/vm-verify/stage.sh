#!/usr/bin/env bash
# 构建 release 二进制并打成 VM 验证用的 staging tar。
#
# 用法：
#   bash irisos/vm-verify/stage.sh
# 可选环境变量：
#   IRISOS_REPO_ROOT  仓库根（默认脚本所在目录的 ../..）
#   IRISOS_DIST       产物目录（默认 <repo>/irisos/dist，已被 irisos/.gitignore 忽略）
set -euo pipefail

SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO_ROOT=${IRISOS_REPO_ROOT:-$(cd "$SCRIPT_DIR/../.." && pwd)}
DIST=${IRISOS_DIST:-$REPO_ROOT/irisos/dist}
STAGE=$DIST/stage
TARBALL=$DIST/iris-staging.tar.gz
BINS=(irish khala infer skill boxes)

case "$(uname -m)" in
  x86_64|amd64) INTERP=/lib64/ld-linux-x86-64.so.2 ;;
  aarch64|arm64) INTERP=/lib64/ld-linux-aarch64.so.1 ;;
  *)
    echo "不支持的架构 $(uname -m)：只支持 x86_64 与 aarch64" >&2
    exit 1
    ;;
esac

command -v patchelf >/dev/null 2>&1 || {
  echo "缺少 patchelf（nix devShell 里应可用）" >&2
  exit 1
}

cd "$REPO_ROOT"
cargo build --release --locked

mkdir -p "$DIST"
for bin in "${BINS[@]}"; do
  install -Dm0755 "target/release/$bin" "$DIST/$bin"
done

rm -rf "$STAGE"
mkdir -p \
  "$STAGE/usr/bin" \
  "$STAGE/usr/libexec/irisos" \
  "$STAGE/usr/lib/systemd/system" \
  "$STAGE/usr/lib/systemd/user" \
  "$STAGE/usr/lib/sysusers.d" \
  "$STAGE/usr/lib/tmpfiles.d"

for bin in "${BINS[@]}"; do
  install -m 0755 "$DIST/$bin" "$STAGE/usr/bin/$bin"
done

# nix devShell 里构建的二进制解释器指向 /nix/store 下的 glibc，Fedora 镜像里没有
# 这个路径。与 Containerfile 一致：把解释器改成系统路径并设置 RPATH。
for bin in "${BINS[@]}"; do
  patchelf --set-interpreter "$INTERP" --set-rpath /lib64:/usr/lib64 "$STAGE/usr/bin/$bin"
done

install -m 0755 "$REPO_ROOT/irisos/provision.sh" \
  "$REPO_ROOT/irisos/render-config.py" \
  "$STAGE/usr/libexec/irisos/"
install -m 0644 "$REPO_ROOT/irisos/systemd/system/iris-infer.service" \
  "$STAGE/usr/lib/systemd/system/"
install -m 0644 "$REPO_ROOT/irisos/systemd/user/"*.service \
  "$STAGE/usr/lib/systemd/user/"
install -m 0644 "$REPO_ROOT/irisos/sysusers/iris.conf" \
  "$STAGE/usr/lib/sysusers.d/"
install -m 0644 "$REPO_ROOT/irisos/tmpfiles/iris.conf" \
  "$STAGE/usr/lib/tmpfiles.d/"

# 沙箱镜像归档：run.sh 会验证 /usr/share/iris/boxes/sandbox-image.tar 存在且可
# 被 iris 用 podman load，因此把 build.sh 产出的 dist/boxes-image.tar 也打进
# staging。没产出时给出提示（run.sh 的归档检查会如实 FAIL）。
if [ -s "$DIST/boxes-image.tar" ]; then
  install -d -m 0755 "$STAGE/usr/share/iris/boxes"
  install -m 0644 "$DIST/boxes-image.tar" \
    "$STAGE/usr/share/iris/boxes/sandbox-image.tar"
else
  echo "注意：$DIST/boxes-image.tar 不存在，staging 里没有沙箱镜像归档；" \
    "先跑 bash .agents/skills/irisos-build/scripts/build.sh（可加 IRISOS_SKIP_CARGO=1 IRISOS_SKIP_PODMAN=1）产出" >&2
fi

tar -czf "$TARBALL" -C "$STAGE" .

# run.sh 也要经 serve.py 从 irisos/dist 下提供，复制一份到 dist。
install -m 0755 "$SCRIPT_DIR/run.sh" "$DIST/run.sh"

echo "staged: $TARBALL ($(du -h "$TARBALL" | cut -f1))，interpreter=$INTERP"
