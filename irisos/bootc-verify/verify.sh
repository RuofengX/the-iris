#!/usr/bin/env bash
# bootc 验证机的宿主机侧验证驱动（不依赖 cloud-init）。
#
# 依次做：
#   1. 等 SSH 就绪（默认用 to-qcow2.sh 注入的主用户 iris；不行再试 iris-admin/root）；
#   2. 把 guest-check.sh、SSH 公钥、API key（或占位 key）、HTTP token 传到验证机；
#   3. 用 sudo 在验证机里跑 guest-check.sh（provision + 逐项断言），输出流式写到
#      终端与 report.log；
#   4. 再用宿主侧的端口转发（127.0.0.1:18082）复验对外 HTTP 的 401 与
#      /healthz、卡片端点；
#   5. 写汇总，最后打印 === ALL DONE ===。
#
# 单条断言失败不中断后续项（与 irisos/vm-verify/run.sh 一致），汇总时有 FAIL 则
# 退出码 1。
#
# 可选环境变量（都有默认值）：
#   DISK             qcow2 磁盘（默认 <OUT>/bootc-verify.qcow2）
#   SSH_KEY          SSH 私钥（默认 <OUT>/ssh-key）
#   SSH_PORT         宿主本机转到 guest 22 的端口（默认 2225）
#   HTTP_PORT        宿主本机转到 guest 8080 的端口（默认 18082）
#   SSH_USER         登录验证机的用户（默认 iris，to-qcow2.sh 注入的主用户）
#   PRIMARY_USER     验证机内的主用户（默认 iris，与 SSH_USER 无关）
#   REPORT           报告文件（默认 <OUT>/report.log）
#   BOOTC_API_KEY_FILE  provider API key 文件；默认用 <DIST>/vm-api-key.txt，
#                       没有就用占位 key（模型调用失败会标 INFO）
#   BOOTC_CONFIG_FILE   可选的 irisos.toml；给了就上传并给 provision.sh 传
#                       --config-file，不给则用镜像内烘进去的无密钥副本
#   BOOTC_SSH_TIMEOUT   等 SSH 就绪的秒数（默认 300）
set -uo pipefail

SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
WT=${IRISOS_REPO_ROOT:-$(cd "$SCRIPT_DIR/../.." && pwd)}
DIST=${IRISOS_DIST:-$WT/irisos/dist}
OUT=${BOOTC_VERIFY_DIR:-$DIST/bootc-verify}

DISK=${DISK:-$OUT/bootc-verify.qcow2}
SSH_KEY=${SSH_KEY:-$OUT/ssh-key}
SSH_PORT=${SSH_PORT:-2225}
HTTP_PORT=${HTTP_PORT:-18082}
SSH_USER=${SSH_USER:-iris}
PRIMARY_USER=${PRIMARY_USER:-iris}
REPORT=${REPORT:-$OUT/report.log}
SSH_TIMEOUT=${BOOTC_SSH_TIMEOUT:-300}
SERIAL_LOG=${SERIAL_LOG:-$OUT/serial.log}
GUEST_LOG=$OUT/guest-check.log
HOST_BODY=$OUT/host-body.txt
HTTP_TOKEN_FILE=$OUT/http-token.txt
API_KEY_FILE=$OUT/vm-api-key.txt
PLACEHOLDER_API_KEY=placeholder-api-key-not-real

PASS=0
FAIL=0
INFO=0
g_pass=0
g_fail=0
g_info=0

export LC_ALL=C
# 整段输出同时进 report.log（console 看得见，事后可查）。
mkdir -p "$OUT"
: > "$REPORT"
exec > >(tee -a "$REPORT") 2>&1

pass() { echo "PASS: $*"; PASS=$((PASS + 1)); }
fail() { echo "FAIL: $*"; FAIL=$((FAIL + 1)); }
info() { echo "INFO: $*"; INFO=$((INFO + 1)); }

check_eq() { # label expected actual
  if [ "$2" = "$3" ]; then
    pass "$1（$3）"
  else
    fail "$1：期望 $2，实际 $3"
  fi
}

check_contains() { # label needle text
  if printf '%s' "$3" | grep -qF -- "$2"; then
    pass "$1"
  else
    fail "$1：输出里没有 $2"
  fi
}

finish() {
  local total_pass=$((PASS + g_pass)) total_fail=$((FAIL + g_fail)) total_info=$((INFO + g_info))
  echo "=== SUMMARY: PASS=$total_pass FAIL=$total_fail INFO=$total_info ==="
  echo "（宿主侧 PASS=$PASS FAIL=$FAIL INFO=$INFO；验证机内 PASS=$g_pass FAIL=$g_fail INFO=$g_info）"
  echo "报告：$REPORT"
  echo "=== ALL DONE ==="
  # report 由 exec 的 process substitution tee 写盘；关闭 fd 让 tee 收到 EOF 并
  # 刷盘后再退出（否则函数返回时 report.log 最后几行可能还没写完）。
  exec 1>&- 2>&-
  sleep 0.2
  if [ "$total_fail" -gt 0 ]; then
    exit 1
  fi
  exit 0
}

if [ ! -f "$SSH_KEY" ]; then
  fail "缺少 SSH 私钥：$SSH_KEY（先跑 bash irisos/bootc-verify/to-qcow2.sh）"
  finish
fi

SSH_OPTS=(
  -i "$SSH_KEY"
  -p "$SSH_PORT"
  -o StrictHostKeyChecking=no
  -o UserKnownHostsFile=/dev/null
  -o ConnectTimeout=5
  -o BatchMode=yes
  -o LogLevel=ERROR
)
SCP_OPTS=(
  -i "$SSH_KEY"
  -P "$SSH_PORT"
  -o StrictHostKeyChecking=no
  -o UserKnownHostsFile=/dev/null
  -o ConnectTimeout=5
  -o BatchMode=yes
  -o LogLevel=ERROR
)

# 对外 HTTP 的 Bearer token：每次随机生成，0600。
if [ ! -s "$HTTP_TOKEN_FILE" ]; then
  ( umask 077; python3 -c 'import secrets; print(secrets.token_hex(24))' > "$HTTP_TOKEN_FILE" )
fi
chmod 0600 "$HTTP_TOKEN_FILE"
TOKEN=$(cat "$HTTP_TOKEN_FILE")

# provider API key：优先用已有的真实 key，没有就写占位 key（模型调用会失败并标 INFO）。
if [ -z "${BOOTC_API_KEY_FILE:-}" ] && [ -s "$DIST/vm-api-key.txt" ]; then
  BOOTC_API_KEY_FILE=$DIST/vm-api-key.txt
fi
if [ -n "${BOOTC_API_KEY_FILE:-}" ] && [ -s "$BOOTC_API_KEY_FILE" ]; then
  if [ "$BOOTC_API_KEY_FILE" != "$API_KEY_FILE" ]; then
    install -m 0600 "$BOOTC_API_KEY_FILE" "$API_KEY_FILE"
  fi
else
  ( umask 077; printf '%s\n' "$PLACEHOLDER_API_KEY" > "$API_KEY_FILE" )
  info "没有真实 API key，使用占位 key（$API_KEY_FILE）；模型调用失败会标 INFO"
fi
chmod 0600 "$API_KEY_FILE"

# 宿主机侧 HTTP 检查（curl）：状态码写到 stdout，body 存到 $HOST_BODY。
host_http_code() {
  curl -s -o "$HOST_BODY" -w '%{http_code}' -m 15 "$@" || true
}

# --- 1. 等 SSH 就绪 ---
ssh_try() { # user
  ssh "${SSH_OPTS[@]}" "$1@127.0.0.1" true >/dev/null 2>&1
}

wait_ssh_user() { # user timeout_seconds
  local user="$1" limit="$2" end
  end=$(( $(date +%s) + limit ))
  while [ "$(date +%s)" -lt "$end" ]; do
    if ssh_try "$user"; then
      return 0
    fi
    sleep 3
  done
  return 1
}

echo "=== 等待 SSH（${SSH_USER}@127.0.0.1:$SSH_PORT，最多 ${SSH_TIMEOUT} 秒） ==="
[ -f "$DISK" ] || info "找不到磁盘 $DISK（验证机已在跑时不影响；否则先跑 to-qcow2.sh + launch-qemu.sh）"
TARGET=""
if wait_ssh_user "$SSH_USER" "$SSH_TIMEOUT"; then
  TARGET="$SSH_USER@127.0.0.1"
  pass "SSH 以 $SSH_USER 登录成功（$SSH_USER@127.0.0.1:$SSH_PORT）"
else
  fail "SSH 以 $SSH_USER 登录失败（${SSH_TIMEOUT} 秒内没等到 sshd，或镜像里没有用户 $SSH_USER）"
  # 回退：确认是不是只有 iris 用户不在（如 bootc-image-builder 没接受 config.toml）。
  for fallback in iris-admin root; do
    [ "$fallback" = "$SSH_USER" ] && continue
    if wait_ssh_user "$fallback" 10; then
      TARGET="$fallback@127.0.0.1"
      pass "SSH 回退用 $fallback 登录成功"
      break
    fi
    info "SSH 回退用户 $fallback 也登录不上"
  done
fi

if [ -z "$TARGET" ]; then
  echo "---- 串口日志尾部（$SERIAL_LOG）----"
  tail -30 "$SERIAL_LOG" 2>/dev/null || echo "（没有 $SERIAL_LOG）"
  echo "---- 提示 ----"
  echo "1. 先确认验证机在跑：bash irisos/bootc-verify/launch-qemu.sh"
  echo "2. 确认 to-qcow2.sh 的 config.toml 已把用户 $SSH_USER 与 ssh-key.pub 注入镜像"
  echo "   （bootc 镜像默认没有 root 密码，也没有任何本地用户，不注入就登不上）"
  finish
fi

# --- 2. 上传验证脚本与文件 ---
UPLOAD_OK=1
echo "=== 上传验证文件到 $TARGET ==="
scp "${SCP_OPTS[@]}" "$SCRIPT_DIR/guest-check.sh" \
  "$TARGET:/tmp/bootc-verify-guest-check.sh" >/dev/null || { fail "上传 guest-check.sh 失败"; UPLOAD_OK=0; }
scp "${SCP_OPTS[@]}" "$SSH_KEY.pub" \
  "$TARGET:/tmp/bootc-verify-ssh-key.pub" >/dev/null || { fail "上传 ssh-key.pub 失败"; UPLOAD_OK=0; }
scp "${SCP_OPTS[@]}" "$API_KEY_FILE" \
  "$TARGET:/tmp/bootc-verify-api-key.txt" >/dev/null || { fail "上传 API key 文件失败"; UPLOAD_OK=0; }
scp "${SCP_OPTS[@]}" "$HTTP_TOKEN_FILE" \
  "$TARGET:/tmp/bootc-verify-http-token.txt" >/dev/null || { fail "上传 HTTP token 失败"; UPLOAD_OK=0; }
EXTRA_ARGS="--api-key-file /tmp/bootc-verify-api-key.txt --ssh-key-file /tmp/bootc-verify-ssh-key.pub --http-token-file /tmp/bootc-verify-http-token.txt --primary-user $PRIMARY_USER"
if [ -n "${BOOTC_CONFIG_FILE:-}" ] && [ -s "$BOOTC_CONFIG_FILE" ]; then
  scp "${SCP_OPTS[@]}" "$BOOTC_CONFIG_FILE" \
    "$TARGET:/tmp/bootc-verify-config.toml" >/dev/null || { fail "上传 irisos.toml 失败"; UPLOAD_OK=0; }
  EXTRA_ARGS="$EXTRA_ARGS --config-file /tmp/bootc-verify-config.toml"
fi
[ "$UPLOAD_OK" = 1 ] && pass "验证文件已上传到验证机 /tmp"
if [ "$UPLOAD_OK" != 1 ]; then
  finish
fi

# --- 3. 验证机内检查（sudo 用 config.toml 注入的密码） ---
# 登录 shell 被 provision.sh 改成 /usr/bin/irish；ssh 远程命令会经 irish -c 执行，
# 所以这里只传一条简单命令（不带 shell 元字符）。
PW_FILE=$OUT/iris-password.txt
PW=$(cat "$PW_FILE" 2>/dev/null || true)
[ -n "$PW" ] || info "没有 $PW_FILE：如果验证机还没 provision，sudo 会要密码而失败"
echo "=== 验证机内检查（guest-check.sh） ==="
set +e
printf '%s\n' "$PW" | ssh "${SSH_OPTS[@]}" "$TARGET" \
  "sudo -S /bin/bash /tmp/bootc-verify-guest-check.sh $EXTRA_ARGS" 2>&1 | tee "$GUEST_LOG"
GUEST_RC=${PIPESTATUS[1]}
g_pass=$(grep -c '^PASS: ' "$GUEST_LOG" || true)
g_fail=$(grep -c '^FAIL: ' "$GUEST_LOG" || true)
g_info=$(grep -c '^INFO: ' "$GUEST_LOG" || true)
if [ "$GUEST_RC" -eq 0 ]; then
  pass "guest-check.sh 返回码 0"
else
  fail "guest-check.sh 返回码 $GUEST_RC（验证机内 PASS=$g_pass FAIL=$g_fail INFO=$g_info）"
fi

# --- 4. 宿主机侧对外 HTTP 再验一次 ---
echo "=== 宿主机侧 HTTP（http://127.0.0.1:${HTTP_PORT}） ==="
HTTP="http://127.0.0.1:$HTTP_PORT"
for _ in $(seq 1 15); do
  code=$(host_http_code "$HTTP/healthz")
  [ "$code" = 200 ] && break
  sleep 2
done
code=$(host_http_code "$HTTP/healthz")
check_eq "宿主侧 /healthz 无 token 返回 200" 200 "$code"
code=$(host_http_code "$HTTP/cards")
check_eq "宿主侧 /cards 无 token 返回 401" 401 "$code"
code=$(host_http_code -H 'Authorization: Bearer wrong' "$HTTP/cards")
check_eq "宿主侧 /cards 错误 token 返回 401" 401 "$code"
code=$(host_http_code -H "Authorization: Bearer $TOKEN" "$HTTP/cards")
check_eq "宿主侧 GET /cards 带 token 返回 200" 200 "$code"
code=$(host_http_code -H "Authorization: Bearer $TOKEN" \
  "$HTTP/agents/iris/.well-known/agent-card.json")
check_eq "宿主侧 GET /agents/iris/.well-known/agent-card.json 带 token 返回 200" 200 "$code"
check_contains "宿主侧卡片端点响应包含 name" '"name"' "$(cat "$HOST_BODY" 2>/dev/null || true)"

finish
