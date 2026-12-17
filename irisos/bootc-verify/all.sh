#!/usr/bin/env bash
# 一次跑完 bootc 真机镜像验证：to-qcow2.sh → launch-qemu.sh → verify.sh。
#
# 用法（仓库根为当前目录）：
#   bash irisos/bootc-verify/all.sh
# 可选环境变量跳过步骤（例如已转换好 qcow2 只想重启+验证）：
#   SKIP_TO_QCOW2=1  跳过 to-qcow2.sh（复用已有 bootc-verify.qcow2）
#   SKIP_LAUNCH=1    跳过 launch-qemu.sh（验证机已在跑）
#   SKIP_VERIFY=1    跳过 verify.sh（只建盘并启动）
# 各步骤自身的环境变量（DISK/SSH_PORT/HTTP_PORT/BOOTC_API_KEY_FILE 等）透传。
set -euo pipefail

SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)

echo "[bootc-verify] 步骤 1/3：bootc 镜像 → qcow2"
if [ "${SKIP_TO_QCOW2:-0}" = 1 ]; then
  echo "[bootc-verify] SKIP_TO_QCOW2=1，跳过"
else
  bash "$SCRIPT_DIR/to-qcow2.sh"
fi

echo "[bootc-verify] 步骤 2/3：启动 qemu"
if [ "${SKIP_LAUNCH:-0}" = 1 ]; then
  echo "[bootc-verify] SKIP_LAUNCH=1，跳过"
else
  bash "$SCRIPT_DIR/launch-qemu.sh"
fi

echo "[bootc-verify] 步骤 3/3：验证"
if [ "${SKIP_VERIFY:-0}" = 1 ]; then
  echo "[bootc-verify] SKIP_VERIFY=1，跳过"
else
  bash "$SCRIPT_DIR/verify.sh"
fi
