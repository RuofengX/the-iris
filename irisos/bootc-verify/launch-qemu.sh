#!/usr/bin/env bash
# 直接用宿主的 /usr/bin/qemu-system-x86_64 启动 bootc 验证机。
#
# 不调用任何 libvirt 命令（不要用 libvirt，会碰到用户已有的域）；
# qemu 与 pidfile 操作都经 flatpak-spawn --host 落到宿主。
#
# 用法（仓库根为当前目录）：
#   bash irisos/bootc-verify/launch-qemu.sh
# 可选环境变量（都有默认值）：
#   DISK         qcow2 磁盘（默认 <OUT>/bootc-verify.qcow2，由 to-qcow2.sh 产出）
#   SSH_PORT     宿主本机转到 guest 22 的端口（默认 2225）
#   HTTP_PORT    宿主本机转到 guest 8080 的端口（默认 18082）
#   MEM          guest 内存 MB（默认 4096）
#   CPUS         guest vCPU 数（默认 2）
#   MAC          guest 网卡 MAC（默认 52:54:00:bc:0c:01）
#   SERIAL_LOG   串口日志（默认 <OUT>/serial.log）
#   PIDFILE      qemu pidfile（默认 <OUT>/qemu.pid）
#   QEMU         宿主的 qemu 可执行文件（默认 /usr/bin/qemu-system-x86_64）
#   FLATPAK_SPAWN  flatpak-spawn 命令（默认 flatpak-spawn；没有它时退回直接调用）
set -euo pipefail

SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
WT=${IRISOS_REPO_ROOT:-$(cd "$SCRIPT_DIR/../.." && pwd)}
DIST=${IRISOS_DIST:-$WT/irisos/dist}
OUT=${BOOTC_VERIFY_DIR:-$DIST/bootc-verify}

DISK=${DISK:-$OUT/bootc-verify.qcow2}
SSH_PORT=${SSH_PORT:-2225}
HTTP_PORT=${HTTP_PORT:-18082}
MEM=${MEM:-4096}
CPUS=${CPUS:-2}
MAC=${MAC:-52:54:00:bc:0c:01}
SERIAL_LOG=${SERIAL_LOG:-$OUT/serial.log}
PIDFILE=${PIDFILE:-$OUT/qemu.pid}
QEMU=${QEMU:-/usr/bin/qemu-system-x86_64}
FLATPAK_SPAWN=${FLATPAK_SPAWN:-flatpak-spawn}
NAME=irisos-bootc-verify

die() { printf '[bootc-verify] 错误：%s\n' "$*" >&2; exit 1; }

host_exec() {
  if command -v "$FLATPAK_SPAWN" >/dev/null 2>&1; then
    "$FLATPAK_SPAWN" --host "$@"
  else
    "$@"
  fi
}

for port in "$SSH_PORT" "$HTTP_PORT"; do
  case "$port" in
    ''|*[!0-9]*)
      die "端口必须是数字：$port"
      ;;
  esac
done

[ -f "$DISK" ] || die "找不到磁盘：$DISK（先跑 bash irisos/bootc-verify/to-qcow2.sh）"
host_exec test -x "$QEMU" || die "宿主上没有可执行的 $QEMU（可用 QEMU=... 指定）"
host_exec test -e /dev/kvm || die "宿主没有 /dev/kvm：验证机需要 KVM 加速（-enable-kvm -cpu host）"
if ! host_exec test -w "$DISK"; then
  die "磁盘不可写：$DISK（bootc-image-builder 以 root 运行，产物属主可能是 root；\n     先执行 sudo chown $(id -u):$(id -g) $DISK）"
fi

# 启动前停掉自己的旧 qemu：只读本工具自己的 pidfile，不碰其他进程。
if [ -f "$PIDFILE" ]; then
  OLD_PID=$(cat "$PIDFILE" 2>/dev/null || true)
  case "$OLD_PID" in
    ''|*[!0-9]*)
      ;;
    *)
      if host_exec kill -0 "$OLD_PID" 2>/dev/null; then
        echo "停止已在运行的验证机：pid=$OLD_PID"
        host_exec kill "$OLD_PID" 2>/dev/null || true
        for _ in $(seq 1 20); do
          host_exec kill -0 "$OLD_PID" 2>/dev/null || break
          sleep 0.5
        done
        if host_exec kill -0 "$OLD_PID" 2>/dev/null; then
          host_exec kill -9 "$OLD_PID" 2>/dev/null || true
        fi
      fi
      ;;
  esac
  rm -f "$PIDFILE"
fi

rm -f "$SERIAL_LOG"

host_exec "$QEMU" \
  -name "$NAME" \
  -enable-kvm -cpu host -smp "$CPUS" -m "$MEM" \
  -machine q35 \
  -drive "file=$DISK,if=virtio,format=qcow2" \
  -netdev "user,id=n0,hostfwd=tcp:127.0.0.1:${SSH_PORT}-:22,hostfwd=tcp:127.0.0.1:${HTTP_PORT}-:8080" \
  -device "virtio-net-pci,netdev=n0,mac=$MAC" \
  -display none -serial "file:$SERIAL_LOG" -monitor none \
  -daemonize -pidfile "$PIDFILE"

for _ in $(seq 1 20); do
  [ -s "$PIDFILE" ] && break
  sleep 0.3
done
[ -s "$PIDFILE" ] || die "qemu 启动后没写 pidfile：$PIDFILE（看 $SERIAL_LOG）"

echo "验证机已启动：pid=$(cat "$PIDFILE")"
echo "  disk=$DISK"
echo "  serial=$SERIAL_LOG"
echo "  ssh: ssh -i $OUT/ssh-key -p $SSH_PORT iris@127.0.0.1（sudo 密码在 $OUT/iris-password.txt）"
echo "  http: http://127.0.0.1:$HTTP_PORT（映射到 guest 8080）"
echo "  验证：bash irisos/bootc-verify/verify.sh"
echo "  收尾：flatpak-spawn --host kill \$(cat $PIDFILE)（在宿主上可直接 kill \$(cat $PIDFILE)）"
