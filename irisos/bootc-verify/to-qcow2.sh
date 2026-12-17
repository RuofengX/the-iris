#!/usr/bin/env bash
# 用宿主 rootful podman 的 bootc-image-builder，把本地已有的 bootc 镜像转成 qcow2。
#
# 用法（仓库根为当前目录）：
#   bash irisos/bootc-verify/to-qcow2.sh
# 可选环境变量：
#   IRISOS_REPO_ROOT    仓库根（默认脚本目录的 ../..）
#   IRISOS_DIST         产物目录（默认 <WT>/irisos/dist，已被 irisos/.gitignore 忽略）
#   BOOTC_VERIFY_DIR    本工具产物目录（默认 <DIST>/bootc-verify）
#   BOOTC_SOURCE_IMAGE  本地 rootful podman 里的源镜像（默认 localhost/irisos:dev；
#                       必须带 localhost/ 前缀，否则 BIB 会按 docker.io/library/... 找不到）
#   BOOTC_BUILDER_IMAGE bootc-image-builder 镜像（默认 quay.io/centos-bootc/bootc-image-builder:latest；
#                       当前网络下 quay.io/osbuild/bootc-image-builder 返回 unauthorized，
#                       centos-bootc 的构建器对任意 bootc 镜像通用）
#   BOOTC_ROOTFS        qcow2 的根文件系统类型（默认 xfs；本机实测：不传时
#                       centos-bootc 的 bootc-image-builder 报
#                       「missing required info: DefaultRootFs」）
#   BOOTC_USER          注入镜像的用户名（默认 iris，主用户）
#   BOOTC_SSH_KEY       注入镜像的 SSH 私钥路径（默认 <OUT>/ssh-key，自动生成密钥对）
#   BOOTC_PASSWORD_FILE 注入用户密码的文件（默认 <OUT>/iris-password.txt，自动生成）
#   FLATPAK_SPAWN       flatpak-spawn 命令（默认 flatpak-spawn；没有它时自动退回直接调用）
#
# 产物都在 <OUT> 下：config.toml、blueprint.toml、ssh-key(.pub)、iris-password.txt、
# bootc-verify.qcow2。
set -euo pipefail

SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
WT=${IRISOS_REPO_ROOT:-$(cd "$SCRIPT_DIR/../.." && pwd)}
DIST=${IRISOS_DIST:-$WT/irisos/dist}
OUT=${BOOTC_VERIFY_DIR:-$DIST/bootc-verify}

BUILDER_IMAGE=${BOOTC_BUILDER_IMAGE:-quay.io/centos-bootc/bootc-image-builder:latest}
ROOTFS=${BOOTC_ROOTFS:-xfs}
SOURCE_IMAGE=${BOOTC_SOURCE_IMAGE:-localhost/irisos:dev}
USER_NAME=${BOOTC_USER:-iris}
SSH_KEY=${BOOTC_SSH_KEY:-$OUT/ssh-key}
PASSWORD_FILE=${BOOTC_PASSWORD_FILE:-$OUT/iris-password.txt}
FLATPAK_SPAWN=${FLATPAK_SPAWN:-flatpak-spawn}

CONFIG_TOML=$OUT/config.toml
BLUEPRINT_TOML=$OUT/blueprint.toml
QCOW2=$OUT/bootc-verify.qcow2

log() { printf '[bootc-verify] %s\n' "$*"; }
warn() { printf '[bootc-verify] 警告：%s\n' "$*" >&2; }
die() { printf '[bootc-verify] 错误：%s\n' "$*" >&2; exit 1; }

# 宿主的 podman 是 rootful 的，经 flatpak-spawn --host 调 sudo -n podman（宿主与
# 当前环境共享文件系统与路径）；直接在宿主上跑本脚本时退回直接调用。
host_podman() {
  if command -v "$FLATPAK_SPAWN" >/dev/null 2>&1; then
    "$FLATPAK_SPAWN" --host sudo -n podman "$@"
  else
    sudo -n podman "$@"
  fi
}

host_exec() {
  if command -v "$FLATPAK_SPAWN" >/dev/null 2>&1; then
    "$FLATPAK_SPAWN" --host "$@"
  else
    "$@"
  fi
}

mkdir -p "$OUT"
chmod 0700 "$OUT"

# SSH 密钥对：公钥写进 config.toml 注入镜像；verify.sh 用私钥登录。
if [ ! -f "$SSH_KEY" ]; then
  log "生成 SSH 密钥对：$SSH_KEY"
  ssh-keygen -q -t ed25519 -N '' -C irisos-bootc-verify -f "$SSH_KEY"
fi
[ -s "$SSH_KEY.pub" ] || die "缺少 SSH 公钥：$SSH_KEY.pub"

# 注入用户 iris 的密码。bootc 镜像默认没有 root 密码，也还没有任何本地用户；
# 没有密码就没法在验证机里用 sudo 跑 provision.sh（公钥登录只解决登录）。
if [ ! -s "$PASSWORD_FILE" ]; then
  log "生成注入用户 $USER_NAME 的密码文件：$PASSWORD_FILE"
  ( umask 077; python3 -c 'import secrets; print(secrets.token_urlsafe(18))' \
      > "$PASSWORD_FILE" )
fi
chmod 0600 "$PASSWORD_FILE"

PUB_KEY=$(cat "$SSH_KEY.pub")
PASSWORD=$(cat "$PASSWORD_FILE")

# bootc-image-builder 的 --config 配置：注入一个可登录用户（wheel 组即 sudo）。
# 格式按 bootc-image-builder 官方 README 的 Customizations 示例：
#   [[customizations.user]]
#   name = "user"
#   password = "password"
#   key = "ssh-ed25519 AAAA..."
#   groups = ["wheel"]
# 不写 shell 字段：登录 shell 由首次启动的 provision.sh 设成 /usr/bin/irish（老版本
# BIB 不一定认 shell 字段，这里不依赖它）。
cat > "$CONFIG_TOML" <<EOF
# 由 irisos/bootc-verify/to-qcow2.sh 生成（含密码与公钥，只在 irisos/dist 下，不入库）。
# bootc-image-builder --config 配置：注入验证用的主用户 $USER_NAME。
[[customizations.user]]
name = "$USER_NAME"
key = "$PUB_KEY"
password = "$PASSWORD"
groups = ["wheel"]
EOF
chmod 0600 "$CONFIG_TOML"

# blueprint.toml：同一份 customizations 的 image-builder blueprint 写法，供人工核对/
# 备用；本次转换只把 config.toml 传给 bootc-image-builder --config。
cat > "$BLUEPRINT_TOML" <<EOF
# 由 irisos/bootc-verify/to-qcow2.sh 生成；内容与 config.toml 一致（blueprint 写法）。
# 本工具把它当备份/对照，bootc-image-builder 实际读的是 config.toml。
name = "irisos-bootc-verify"
description = "irisOS bootc 验证机注入用户 $USER_NAME"
version = "1.0"

[[customizations.user]]
name = "$USER_NAME"
key = "$PUB_KEY"
password = "$PASSWORD"
groups = ["wheel"]
EOF
chmod 0600 "$BLUEPRINT_TOML"

# 源镜像必须在宿主 rootful podman 的存储里（--local 从容器内挂载的
# /var/lib/containers/storage 读，rootless 存储里是另一个副本）。
if ! host_podman image exists "$SOURCE_IMAGE"; then
  die "宿主 rootful podman 里没有 $SOURCE_IMAGE；先在宿主 rootful podman 里构建
     （bash .agents/skills/irisos-build/scripts/build.sh），或用 BOOTC_SOURCE_IMAGE 指定镜像"
fi

log "拉取 bootc-image-builder：$BUILDER_IMAGE"
host_podman pull "$BUILDER_IMAGE" \
  || die "拉取 $BUILDER_IMAGE 失败（需要网络或本地缓存，可用 BOOTC_BUILDER_IMAGE 换镜像）"

# 每次重建：清掉上次的中间产物，避免残留 disk.qcow2 掩盖本次失败。
rm -f "$QCOW2"
rm -rf "$OUT/qcow2" "$OUT/disk.qcow2" 2>/dev/null || true

# bootc-image-builder 对 SELinux 与容器存储的已知要求：
# - --privileged：要挂载/格式化 loop 设备做镜像构建；
# - --security-opt label=type:unconfined_t：容器域要访问宿主的容器存储与输出目录；
# - 挂载宿主 rootful podman 存储，--local 才能读到 irisos:dev；
# - 挂载输出目录与 /config.toml；
# - /run/libpod 在部分版本/环境下需要，宿主存在就挂上。
RUN_ARGS=(
  run --rm --privileged
  --security-opt label=type:unconfined_t
  -v "$CONFIG_TOML:/config.toml:ro"
  -v "$OUT:/output"
  -v /var/lib/containers/storage:/var/lib/containers/storage
)
if host_exec test -d /run/libpod; then
  RUN_ARGS+=(-v /run/libpod:/run/libpod)
fi
RUN_ARGS+=(
  "$BUILDER_IMAGE"
  --local
  --type qcow2
  --rootfs "$ROOTFS"
  --config /config.toml
  "$SOURCE_IMAGE"
)

log "转换 $SOURCE_IMAGE → $QCOW2（bootc-image-builder，可能需要几分钟）"
host_podman "${RUN_ARGS[@]}" \
  || die "bootc-image-builder 失败；检查上面的输出（参数与 config.toml 字段是否与当前版本一致）"

# bootc-image-builder 以 root（容器内）写产物，文件的属主可能是 root 或 nobody，
# 且只有文件属主能删所在目录里的条目；先把输出目录里的 BIB 产物收回当前用户，
# 否则下面的 mv（需在源目录里 unlink）会报「权限不够」。
fix_owner() {
  [ -e "$1" ] || return 0
  if ! host_exec test -w "$1"; then
    host_exec sudo -n chown -R "$(id -u):$(id -g)" "$1" || return 1
  fi
}
if [ -d "$OUT/qcow2" ] && ! host_exec test -w "$OUT/qcow2"; then
  log "修正 $OUT/qcow2 的属主为 $(id -u):$(id -g)"
  host_exec sudo -n chown -R "$(id -u):$(id -g)" "$OUT/qcow2" \
    || warn "sudo -n chown 不可用，下面的移动可能失败"
fi

# bootc-image-builder 的输出路径随版本略有不同：qcow2/disk.qcow2 或 disk.qcow2。
SRC=""
for cand in "$OUT/qcow2/disk.qcow2" "$OUT/disk.qcow2" "$OUT/bootc-verify.qcow2"; do
  if [ -f "$cand" ]; then
    SRC=$cand
    break
  fi
done
[ -n "$SRC" ] || die "bootc-image-builder 跑完了，但没找到产出的 qcow2（$OUT 下）"
if [ "$SRC" != "$QCOW2" ]; then
  fix_owner "$SRC" || true
  mv -f "$SRC" "$QCOW2"
fi
rmdir "$OUT/qcow2" 2>/dev/null || true
[ -s "$QCOW2" ] || die "产出的 qcow2 为空：$QCOW2"

# bootc-image-builder 在容器里以 root 运行，产物属主是 root/nobody；qemu 由当前用户
# 启动，需要可写磁盘。尝试用同一套 sudo -n 交还给当前用户，失败就给出明确的手动命令。
if ! host_exec test -w "$QCOW2"; then
  log "修正 $QCOW2 的属主为 $(id -u):$(id -g)"
  if ! host_exec sudo -n chown "$(id -u):$(id -g)" "$QCOW2"; then
    warn "sudo -n chown 不可用：$QCOW2 属主仍是 root，qemu 写不了它"
    warn "请在宿主上手动执行：sudo chown $(id -u):$(id -g) $QCOW2"
  fi
fi
# manifest 同样可能是 nobody 的，清掉以免下次 BIB 写入时权限出错（尽力而为）。
if [ -f "$OUT/manifest-qcow2.json" ] && ! host_exec test -w "$OUT/manifest-qcow2.json"; then
  host_exec sudo -n rm -f "$OUT/manifest-qcow2.json" >/dev/null 2>&1 || true
fi

log "完成：$QCOW2（$(du -h "$QCOW2" | cut -f1)）"
log "  config:   $CONFIG_TOML"
log "  blueprint:$BLUEPRINT_TOML"
log "  ssh 私钥: $SSH_KEY（注入用户 $USER_NAME，wheel 组）"
log "  密码文件: $PASSWORD_FILE"
log "下一步：bash irisos/bootc-verify/launch-qemu.sh"
