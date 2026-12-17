#!/usr/bin/env bash
# 直接用 qemu-system-x86_64 启动 irisOS 验证机。
#
# 不调用任何 libvirt 命令，不碰用户已有的 libvirt 域和 virtqemud；只用叠加盘 +
# cloud-init NoCloud seed + qemu user 网络。
#
# 用法：
#   bash irisos/vm-verify/launch.sh
# 可选环境变量（都有默认值）：
#   VM_BASE_IMAGE   Fedora Cloud 45 base qcow2（默认 $HOME/.local/share/libvirt/images/irisos-cloud-45.qcow2）
#   VM_SSH_PORT     SSH 转发端口（默认 2224）
#   VM_HTTP_PORT    对外 HTTP 转发端口，映射到 guest 8080（默认 18081）
#   VM_SERVE_PORT   serve.py 端口，写入 cloud-init user-data（默认 8001）
#   VM_MEM          内存 MB（默认 4096）
#   VM_CPUS         vCPU 数（默认 2）
#   VM_CONFIG       宿主机 irisos.toml（默认 <repo>/irisos.toml；不存在时用已渲染的 irisos/dist/vm-config.toml）
#   VM_API_KEY_FILE provider API key 文件（默认 <dist>/vm-api-key.txt，不入库）
#   VM_INSTANCE_ID  cloud-init instance-id 后缀（默认时间戳）
#   VM_RUNTIME_DIR  运行期文件目录（默认 <dist>/vm-verify，已被 gitignore）
#   VM_MAC          guest 网卡 MAC（默认 52:54:00:ac:d9:88）
set -euo pipefail

SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO_ROOT=${IRISOS_REPO_ROOT:-$(cd "$SCRIPT_DIR/../.." && pwd)}
DIST=${IRISOS_DIST:-$REPO_ROOT/irisos/dist}
VM_VERIFY=$SCRIPT_DIR
RUNTIME=${VM_RUNTIME_DIR:-$DIST/vm-verify}

VM_BASE_IMAGE=${VM_BASE_IMAGE:-$HOME/.local/share/libvirt/images/irisos-cloud-45.qcow2}
VM_SSH_PORT=${VM_SSH_PORT:-2224}
VM_HTTP_PORT=${VM_HTTP_PORT:-18081}
VM_SERVE_PORT=${VM_SERVE_PORT:-8001}
VM_MEM=${VM_MEM:-4096}
VM_CPUS=${VM_CPUS:-2}
VM_NAME=${VM_NAME:-irisos-verify}
VM_MAC=${VM_MAC:-52:54:00:ac:d9:88}
VM_CONFIG=${VM_CONFIG:-$REPO_ROOT/irisos.toml}
VM_API_KEY_FILE=${VM_API_KEY_FILE:-$DIST/vm-api-key.txt}
VM_INSTANCE_ID=${VM_INSTANCE_ID:-$(date +%s)}
QEMU=${QEMU:-qemu-system-x86_64}
QEMU_IMG=${QEMU_IMG:-qemu-img}
SERIAL_LOG=${VM_SERIAL_LOG:-$DIST/serial.log}
REPORT_LOG=${VM_REPORT_LOG:-$DIST/report.log}
PIDFILE=${VM_PIDFILE:-$RUNTIME/qemu.pid}

for port in "$VM_SSH_PORT" "$VM_HTTP_PORT" "$VM_SERVE_PORT"; do
  case "$port" in
    ''|*[!0-9]*)
      echo "端口必须是数字：$port" >&2
      exit 1
      ;;
  esac
done

if [ ! -e /dev/kvm ]; then
  echo "缺少 /dev/kvm：验证机需要 KVM 加速（-enable-kvm -cpu host）" >&2
  exit 1
fi

command -v "$QEMU" >/dev/null 2>&1 || {
  echo "缺少 $QEMU" >&2
  exit 1
}
command -v "$QEMU_IMG" >/dev/null 2>&1 || {
  echo "缺少 $QEMU_IMG" >&2
  exit 1
}

if [ -n "${GENISOIMAGE:-}" ]; then
  ISO_TOOL=$GENISOIMAGE
elif command -v genisoimage >/dev/null 2>&1; then
  ISO_TOOL=genisoimage
elif command -v mkisofs >/dev/null 2>&1; then
  ISO_TOOL=mkisofs
else
  echo "缺少 genisoimage 或 mkisofs" >&2
  exit 1
fi

if [ ! -f "$VM_BASE_IMAGE" ]; then
  echo "找不到基础镜像：$VM_BASE_IMAGE（用 VM_BASE_IMAGE=... 指定 Fedora Cloud qcow2）" >&2
  exit 1
fi

mkdir -p "$DIST" "$RUNTIME"

# 配置：优先把仓库根 irisos.toml 渲染成无密钥副本；否则沿用已经渲染好的 vm-config.toml。
if [ -f "$VM_CONFIG" ]; then
  python3 "$REPO_ROOT/irisos/render-config.py" \
    --config "$VM_CONFIG" --strip-secrets "$DIST/vm-config.toml"
  chmod 0644 "$DIST/vm-config.toml"
elif [ ! -s "$DIST/vm-config.toml" ]; then
  echo "提示：未找到 $VM_CONFIG，也没有已渲染的 $DIST/vm-config.toml；" >&2
  echo "      VM 内将按单元默认配置运行，HTTP/卡片项会失败。" >&2
fi

# SSH 密钥对：公钥经 serve.py 给 run.sh 安装到 iris/iris-admin。
if [ ! -f "$RUNTIME/ssh-key" ]; then
  ssh-keygen -q -t ed25519 -N '' -C irisos-verify -f "$RUNTIME/ssh-key"
fi

# provider API key：只放 gitignore 掉的 dist 下，0600。
if [ -f "$VM_API_KEY_FILE" ] && [ "$VM_API_KEY_FILE" != "$DIST/vm-api-key.txt" ]; then
  install -m 0600 "$VM_API_KEY_FILE" "$DIST/vm-api-key.txt"
fi
if [ ! -s "$DIST/vm-api-key.txt" ]; then
  echo "警告：未找到 API key 文件（VM_API_KEY_FILE=$VM_API_KEY_FILE）；" >&2
  echo "      VM 里模型调用会失败并标成 INFO。" >&2
fi

# 对外 HTTP 的 Bearer token：每次随机生成，0600，由 serve.py 给 run.sh 放进
# /var/lib/iris-infer/iris-infer-http-token。
TOKEN_FILE=$RUNTIME/http-token.txt
if [ ! -s "$TOKEN_FILE" ]; then
  ( umask 077; python3 -c 'import secrets; print(secrets.token_hex(24))' > "$TOKEN_FILE" )
fi
chmod 0600 "$TOKEN_FILE"

# cloud-init seed：在运行期目录生成，不改仓库里跟踪的模板。
rm -rf "$RUNTIME/vm"
mkdir -p "$RUNTIME/vm"
sed "s/8001/${VM_SERVE_PORT}/g" "$VM_VERIFY/vm/user-data" > "$RUNTIME/vm/user-data"
sed "s/@@INSTANCE_ID@@/${VM_INSTANCE_ID}/" "$VM_VERIFY/vm/meta-data" > "$RUNTIME/vm/meta-data"
chmod 0644 "$RUNTIME/vm/user-data" "$RUNTIME/vm/meta-data"
rm -f "$RUNTIME/seed.iso"
"$ISO_TOOL" -quiet -output "$RUNTIME/seed.iso" -volid cidata -joliet -rock "$RUNTIME/vm"

# 叠加盘：基础镜像只读，每次重建干净系统。
OVERLAY=$RUNTIME/overlay.qcow2
rm -f "$OVERLAY"
"$QEMU_IMG" create -f qcow2 -F qcow2 -b "$VM_BASE_IMAGE" "$OVERLAY"

rm -f "$SERIAL_LOG" "$REPORT_LOG" "$PIDFILE"

"$QEMU" \
  -name "$VM_NAME" \
  -enable-kvm -cpu host -smp "$VM_CPUS" -m "$VM_MEM" \
  -machine q35 \
  -drive "file=$OVERLAY,if=virtio,format=qcow2" \
  -cdrom "$RUNTIME/seed.iso" \
  -netdev "user,id=n0,hostfwd=tcp:127.0.0.1:${VM_SSH_PORT}-:22,hostfwd=tcp:127.0.0.1:${VM_HTTP_PORT}-:8080" \
  -device "virtio-net-pci,netdev=n0,mac=${VM_MAC}" \
  -smbios type=1,serial=ds=nocloud \
  -display none -serial "file:$SERIAL_LOG" -monitor none \
  -daemonize -pidfile "$PIDFILE"

echo "验证机已启动：pid=$(cat "$PIDFILE")"
echo "  overlay=$OVERLAY"
echo "  seed=$RUNTIME/seed.iso"
echo "  serial=$SERIAL_LOG"
echo "  report=$REPORT_LOG（先启动 serve.py：python3 irisos/vm-verify/serve.py --port $VM_SERVE_PORT）"
echo "  ssh: ssh -p $VM_SSH_PORT root@127.0.0.1（初始密码见 vm/user-data：irisos）"
echo "  http: http://127.0.0.1:$VM_HTTP_PORT（映射到 guest 8080）"
echo "  收尾：kill \$(cat $PIDFILE)"
