#!/usr/bin/env bash
# irisOS 验证机内的端到端验证脚本。
#
# 由 cloud-init user-data 从宿主 serve.py 下载执行，输出整段 POST 回 /report。
# 逐项断言并打印 PASS/FAIL/INFO；单条命令失败不中断脚本，模型调用失败标 INFO。
set -uo pipefail

SERVE="http://10.0.2.2:${IRISOS_SERVE_PORT:-8001}"
HTTP="http://127.0.0.1:8080"
PASS=0
FAIL=0
INFO=0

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

a2a_check() { # label response
  local label="$1" resp="$2"
  if [ -z "$resp" ]; then
    fail "$label：空响应"
  elif printf '%s' "$resp" | grep -q '模型调用失败'; then
    info "$label：A2A 正常但模型调用失败（占位 key 或上游不可达，不算失败）"
  elif printf '%s' "$resp" | grep -q '"result"'; then
    pass "$label：A2A 返回 result"
  else
    fail "$label：响应异常（$(printf '%s' "$resp" | head -c 200)）"
  fi
}

http_code() { # 把 body 存到 /tmp/iris-body，打印 HTTP 状态码（连接失败为 000）
  curl -s -o /tmp/iris-body -w '%{http_code}' -m 15 "$@" || true
}

finish() {
  echo "=== SUMMARY: PASS=$PASS FAIL=$FAIL INFO=$INFO ==="
  echo "=== ALL DONE ==="
  if [ "$FAIL" -gt 0 ]; then
    exit 1
  fi
  exit 0
}

echo "=== install start ==="
cd /root
curl -fsSL -m 120 "$SERVE/iris-staging.tar.gz" -o /root/iris-staging.tar.gz || {
  fail "下载 iris-staging.tar.gz 失败（serve.py 是否在 $SERVE 运行？）"
  finish
}
tar -xzpf /root/iris-staging.tar.gz -C / || fail "解包 staging 失败"
chmod 0755 /usr/bin/irish /usr/bin/khala /usr/bin/infer /usr/bin/skill /usr/bin/boxes \
  /usr/libexec/irisos/provision.sh 2>/dev/null || true
systemctl daemon-reload || fail "systemctl daemon-reload 失败"
grep -qxF /usr/bin/irish /etc/shells || echo /usr/bin/irish >> /etc/shells

# 清掉可能残留在 /etc 的旧单元副本，统一用 staging 里的 /usr/lib 单元。
rm -f /etc/systemd/system/iris-infer.service \
  /etc/systemd/system/iris-infer.service.d/10-vm.conf \
  /etc/systemd/user/iris-boxes.service \
  /etc/systemd/user/iris-khala.service \
  /etc/systemd/user/iris-skill.service
systemctl daemon-reload || true
systemctl enable iris-infer.service >/dev/null 2>&1 || true
systemd-sysusers >/tmp/sysusers.log 2>&1 || true
cat /tmp/sysusers.log || true

# 从宿主 serve.py 拉验证需要的文件（缺了不中断，后面按项判）。
curl -fsSL -m 10 "$SERVE/vm-verify/ssh-key.pub" -o /root/ssh.pub || info "未取到 ssh-key.pub"
curl -fsSL -m 10 "$SERVE/vm-api-key.txt" -o /root/api-key.txt || info "未取到 vm-api-key.txt（宿主机未提供 API key）"
curl -fsSL -m 10 "$SERVE/vm-config.toml" -o /root/irisos.toml || info "未取到 vm-config.toml（宿主机未提供 irisos.toml）"
curl -fsSL -m 10 "$SERVE/vm-verify/http-token.txt" -o /root/http-token.txt || info "未取到 http-token.txt"

# 对外 HTTP 的 Bearer token：放进 iris-infer 的 StateDirectory，0600、属主 iris-infer。
if [ -s /root/http-token.txt ] && id iris-infer >/dev/null 2>&1; then
  install -d -o iris-infer -g iris-infer -m 0750 /var/lib/iris-infer
  install -o iris-infer -g iris-infer -m 0600 /root/http-token.txt \
    /var/lib/iris-infer/iris-infer-http-token
  check_eq "对外 HTTP token 文件权限" 600 "$(stat -c '%a' /var/lib/iris-infer/iris-infer-http-token)"
else
  info "跳过安装 /var/lib/iris-infer/iris-infer-http-token（缺 token 或 iris-infer 用户未创建）"
fi

echo "=== provision ==="
PROVISION_ARGS=()
if [ -s /root/ssh.pub ]; then
  PROVISION_ARGS+=(--ssh-key-file /root/ssh.pub)
fi
if [ -s /root/irisos.toml ]; then
  chmod 0600 /root/irisos.toml
  PROVISION_ARGS+=(--config-file /root/irisos.toml)
fi
if [ -s /root/api-key.txt ]; then
  chmod 0600 /root/api-key.txt
  PROVISION_ARGS+=(--api-key-file /root/api-key.txt)
else
  rm -f /var/lib/iris/credstore/iris-infer-api-key
fi
/usr/libexec/irisos/provision.sh "${PROVISION_ARGS[@]}" > /root/provision.log 2>&1
PROVISION_RC=$?
cat /root/provision.log || true
echo "PROVISION_RC=$PROVISION_RC"
check_eq "provision.sh 返回码" 0 "$PROVISION_RC"

echo "=== 配置与目录权限 ==="
ls -l /etc/irisos/irisos.toml 2>&1 || true
if [ -f /etc/irisos/irisos.toml ]; then
  check_eq "/etc/irisos/irisos.toml 权限 0600" 600 "$(stat -c '%a' /etc/irisos/irisos.toml)"
  if grep -Eq '^[[:space:]]*api_key[[:space:]]*=' /etc/irisos/irisos.toml; then
    fail "/etc/irisos/irisos.toml 不应包含 api_key"
  else
    pass "/etc/irisos/irisos.toml 不含 api_key"
  fi
else
  info "未安装 /etc/irisos/irisos.toml（宿主机未提供 irisos.toml）"
fi

echo "=== 套接字目录 ==="
ls -ld /run/iris/sockets 2>&1 || true
for i in $(seq 1 20); do
  [ -S /run/iris/sockets/infer.sock ] && break
  sleep 1
done
if [ -d /run/iris/sockets ]; then
  check_eq "/run/iris/sockets 权限 3775" 3775 "$(stat -c '%a' /run/iris/sockets)"
  check_eq "/run/iris/sockets 属组 iris-services" iris-services "$(stat -c '%G' /run/iris/sockets)"
  for sock in infer boxes skill khala; do
    path="/run/iris/sockets/$sock.sock"
    if [ -S "$path" ]; then
      check_eq "$path 属组 iris-services" iris-services "$(stat -c '%G' "$path")"
      check_eq "$path 权限 0660" 660 "$(stat -c '%a' "$path")"
    else
      fail "套接字不存在：$path"
    fi
  done
else
  fail "/run/iris/sockets 不存在"
fi

echo "=== 服务状态 ==="
if systemctl is-active --quiet iris-infer.service; then
  pass "iris-infer.service active"
else
  fail "iris-infer.service 未 active"
  journalctl -u iris-infer.service -b --no-pager 2>&1 | tail -30 || true
fi

UID_IRIS=$(id -u iris 2>/dev/null || echo "")
if [ -n "$UID_IRIS" ]; then
  for unit in podman.socket iris-skill.service iris-khala.service iris-boxes.service; do
    state=$(runuser -u iris -- env XDG_RUNTIME_DIR="/run/user/$UID_IRIS" \
      systemctl --user is-active "$unit" 2>&1 || true)
    check_eq "用户服务 $unit active" active "$state"
  done
else
  fail "主用户 iris 不存在"
fi

echo "=== 沙箱镜像归档 ==="
ARCHIVE=/usr/share/iris/boxes/sandbox-image.tar
if [ -f "$ARCHIVE" ]; then
  ARCHIVE_BYTES=$(stat -c '%s' "$ARCHIVE" 2>/dev/null || echo 0)
  if [ "$ARCHIVE_BYTES" -ge 10485760 ]; then
    pass "沙箱镜像归档存在且大小合理（$ARCHIVE，$((ARCHIVE_BYTES / 1048576)) MiB）"
  else
    fail "沙箱镜像归档过小：$ARCHIVE_BYTES 字节（期望 >= 10 MiB）"
  fi
else
  fail "沙箱镜像归档不存在：$ARCHIVE"
fi
if [ -n "$UID_IRIS" ]; then
  boxes_env=$(runuser -u iris -- env XDG_RUNTIME_DIR="/run/user/$UID_IRIS" \
    systemctl --user show iris-boxes.service -p Environment 2>&1 || true)
  check_contains "iris-boxes 进程环境含 IRIS_BOXES__IMAGE_ARCHIVE" \
    "IRIS_BOXES__IMAGE_ARCHIVE=$ARCHIVE" "$boxes_env"
  if [ -f "$ARCHIVE" ]; then
    # 只用已烘进镜像的文件验证离线导入，不访问网络。
    load_out=$(runuser -u iris -- env XDG_RUNTIME_DIR="/run/user/$UID_IRIS" \
      podman load -i "$ARCHIVE" 2>&1 || true)
    printf '%s\n' "$load_out" | tail -3
    if runuser -u iris -- env XDG_RUNTIME_DIR="/run/user/$UID_IRIS" \
      podman image exists quay.io/fedora/fedora-minimal:42; then
      pass "iris 导入归档后本地有 quay.io/fedora/fedora-minimal:42"
    else
      fail "iris 导入归档后本地没有 quay.io/fedora/fedora-minimal:42（$(printf '%s' "$load_out" | head -c 200)）"
    fi
  else
    info "缺少 $ARCHIVE，跳过 podman load 自检"
  fi
else
  info "主用户 iris 不存在，跳过沙箱镜像归档导入自检"
fi

echo "=== UDS ==="
code=$(http_code --unix-socket /run/iris/sockets/infer.sock http://localhost/healthz)
check_eq "UDS /healthz 返回 200" 200 "$code"
root_card=$(curl -s -m 5 --unix-socket /run/iris/sockets/infer.sock \
  http://localhost/.well-known/agent-card.json 2>&1 || true)
printf '%s\n' "$root_card" | head -c 400
echo
check_contains "UDS 根卡片包含 name" '"name"' "$root_card"
uds_a2a=$(runuser -u iris -- curl -s -m 120 --unix-socket /run/iris/sockets/infer.sock \
  -H 'Content-Type: application/json' -H 'A2A-Version: 1.0' \
  -d '{"jsonrpc":"2.0","id":1,"method":"SendMessage","params":{"message":{"messageId":"m1","role":"ROLE_USER","parts":[{"text":"用一句话回答：1+1等于几？"}]}}}' \
  http://localhost/agents/iris/jsonrpc 2>&1 || true)
printf '%s\n' "$uds_a2a" | head -c 900
echo
a2a_check "UDS A2A" "$uds_a2a"

echo "=== HTTP ==="
TOKEN=""
[ -s /root/http-token.txt ] && TOKEN=$(cat /root/http-token.txt || true)
AUTH=(-H "Authorization: Bearer ${TOKEN:-no-token}")

code=$(http_code "$HTTP/cards")
check_eq "HTTP /cards 无 token 返回 401" 401 "$code"
code=$(http_code -H 'Authorization: Bearer wrong' "$HTTP/cards")
check_eq "HTTP /cards 错误 token 返回 401" 401 "$code"
code=$(http_code "$HTTP/healthz")
check_eq "HTTP /healthz 返回 200" 200 "$code"

code=$(http_code "${AUTH[@]}" "$HTTP/cards")
check_eq "HTTP GET /cards 带 token 返回 200" 200 "$code"

code=$(http_code -X POST "${AUTH[@]}" -H 'Content-Type: application/json' \
  -d '{"id":"verify","name":"验证卡片","description":"HTTP 卡片增删改查验证"}' \
  "$HTTP/cards")
case "$code" in
  200|201) pass "HTTP POST /cards 新建 verify（$code）" ;;
  *) fail "HTTP POST /cards 新建 verify：期望 200/201，实际 $code" ;;
esac

code=$(http_code "${AUTH[@]}" "$HTTP/cards/verify")
check_eq "HTTP GET /cards/verify 返回 200" 200 "$code"
check_contains "GET /cards/verify 含卡片名" "验证卡片" "$(cat /tmp/iris-body 2>/dev/null || true)"

code=$(http_code -X PUT "${AUTH[@]}" -H 'Content-Type: application/json' \
  -d '{"name":"验证卡片二"}' "$HTTP/cards/verify")
check_eq "HTTP PUT /cards/verify 返回 200" 200 "$code"

agent_card=$(curl -s -m 8 "${AUTH[@]}" \
  "$HTTP/agents/verify/.well-known/agent-card.json" 2>&1 || true)
printf '%s\n' "$agent_card" | head -c 400
echo
check_contains "卡片更新同步到 A2A agent-card" "验证卡片二" "$agent_card"

code=$(http_code -X POST "${AUTH[@]}" -H 'Content-Type: application/json' \
  -d '{"id":"verify"}' "$HTTP/cards")
check_eq "HTTP 新建重复 id 返回 409" 409 "$code"
code=$(http_code -X POST "${AUTH[@]}" -H 'Content-Type: application/json' \
  -d '{"id":"Bad Id"}' "$HTTP/cards")
check_eq "HTTP 新建非法 id 返回 400" 400 "$code"

resp=$(curl -s -m 180 "${AUTH[@]}" -H 'Content-Type: application/json' -H 'A2A-Version: 1.0' \
  -d '{"jsonrpc":"2.0","id":1,"method":"SendMessage","params":{"message":{"messageId":"m2","role":"ROLE_USER","parts":[{"text":"用一句话回答：1+1等于几？"}]}}}' \
  "$HTTP/agents/iris/jsonrpc" 2>&1 || true)
printf '%s\n' "$resp" | head -c 1200
echo
a2a_check "HTTP A2A 默认智能体" "$resp"

resp=$(curl -s -m 180 "${AUTH[@]}" -H 'Content-Type: application/json' -H 'A2A-Version: 1.0' \
  -d '{"jsonrpc":"2.0","id":1,"method":"SendMessage","params":{"message":{"messageId":"m3","role":"ROLE_USER","parts":[{"text":"只回复 OK"}]},"metadata":{"iris.mcp":[]}}}' \
  "$HTTP/agents/verify/jsonrpc" 2>&1 || true)
printf '%s\n' "$resp" | head -c 900
echo
a2a_check "HTTP A2A 新建卡片 verify" "$resp"

code=$(http_code -X DELETE "${AUTH[@]}" "$HTTP/cards/verify")
check_eq "HTTP DELETE /cards/verify 返回 204" 204 "$code"

code=$(http_code -X POST "${AUTH[@]}" -H 'Content-Type: application/json' \
  -d '{"id":"persist","name":"持久化"}' "$HTTP/cards")
case "$code" in
  200|201) pass "HTTP POST /cards 新建 persist（$code）" ;;
  *) fail "HTTP POST /cards 新建 persist：期望 200/201，实际 $code" ;;
esac

systemctl restart iris-infer.service
RESTART_RC=$?
echo "RESTART_RC=$RESTART_RC"
for i in $(seq 1 30); do
  code=$(http_code "$HTTP/healthz")
  [ "$code" = 200 ] && break
  sleep 1
done
if systemctl is-active --quiet iris-infer.service; then
  pass "重启后 iris-infer.service active"
else
  fail "重启后 iris-infer.service 未 active"
fi
cards=$(curl -s -m 8 "${AUTH[@]}" "$HTTP/cards" 2>&1 || true)
printf '%s\n' "$cards"
echo
check_contains "重启后卡片持久化（persist 仍在）" '"id":"persist"' "$cards"
if printf '%s' "$cards" | grep -qF '"id":"verify"'; then
  fail "重启后已删除的 verify 卡片仍存在"
else
  pass "重启后已删除的 verify 卡片不再出现"
fi

echo "=== IRISH ==="
if [ -n "$UID_IRIS" ]; then
  out=$(runuser -u iris -- /usr/bin/irish -c 'echo irish-c-ok; echo $((1+2))' 2>&1 || true)
  printf '%s\n' "$out" | head -c 400
echo
  check_contains "irish -c 执行普通命令" "irish-c-ok" "$out"
  check_contains "irish -c 算术展开" "3" "$out"
  out=$(runuser -u iris -- /usr/bin/irish -p '你好' 2>&1 || true)
  printf '%s\n' "$out" | head -c 600
echo
  if [ -z "$out" ]; then
    fail "irish -p 无输出"
  elif printf '%s' "$out" | grep -q '模型调用失败'; then
    info "irish -p：模型调用失败（占位 key 或上游不可达，不算失败）"
  else
    pass "irish -p 返回非空输出"
  fi
else
  fail "主用户 iris 不存在，无法测试 irish"
fi

echo "=== SSHD ==="
sshd_state=$(systemctl is-active sshd 2>&1 || true)
check_eq "sshd active" active "$sshd_state"
ss -ltn 2>/dev/null | grep -E ':(22|8080) ' || true

finish
