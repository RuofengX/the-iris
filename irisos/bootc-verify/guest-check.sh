#!/usr/bin/env bash
# irisOS bootc 验证机内的端到端检查。
#
# 由宿主 verify.sh 上传到验证机 /tmp 并以 root 运行。镜像里的五个二进制、systemd
# 单元与 provision.sh 都已在构建期烘进镜像，所以这里直接从 provision.sh 开始断言，
# 不再下载 staging 包。检查项与断言写法沿用 irisos/vm-verify/run.sh 的第 3-8 步
# （provision 返回码、配置权限、套接字目录、四个单元 active、沙箱归档与 boxes 注入、
# UDS/对外 HTTP 的鉴权与卡片 CRUD、irish -c）。
#
# 镜像只显式装了 python3（不保证有 curl），所以 HTTP 请求用内嵌的 python3 客户端。
# 单条断言失败不中断脚本，逐项打印 PASS/FAIL/INFO。
set -uo pipefail

PRIMARY_USER=${PRIMARY_USER:-iris}
HTTP="http://127.0.0.1:8080"
API_KEY_FILE=""
SSH_KEY_FILE=""
HTTP_TOKEN_FILE=""
CONFIG_FILE=""

while [ "$#" -gt 0 ]; do
  case "$1" in
    --primary-user) PRIMARY_USER="${2:-}"; shift 2 ;;
    --api-key-file) API_KEY_FILE="${2:-}"; shift 2 ;;
    --ssh-key-file) SSH_KEY_FILE="${2:-}"; shift 2 ;;
    --http-token-file) HTTP_TOKEN_FILE="${2:-}"; shift 2 ;;
    --config-file) CONFIG_FILE="${2:-}"; shift 2 ;;
    *) echo "未知参数：$1" >&2; exit 2 ;;
  esac
done

if [ "$(id -u)" -ne 0 ]; then
  echo "guest-check.sh 必须以 root 运行（宿主 verify.sh 用 sudo 启动）" >&2
  exit 2
fi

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

finish() {
  echo "=== GUEST SUMMARY: PASS=$PASS FAIL=$FAIL INFO=$INFO ==="
  if [ "$FAIL" -gt 0 ]; then
    exit 1
  fi
  exit 0
}

# 最小 HTTP 客户端：打印状态码（连接失败为 000），body 写到 --out（默认 /tmp/iris-body）。
cat > /tmp/iris-http.py <<'PY'
#!/usr/bin/env python3
import argparse
import http.client
import socket
import urllib.parse


class UnixHTTPConnection(http.client.HTTPConnection):
    def __init__(self, path, timeout):
        super().__init__("localhost", timeout=timeout)
        self._path = path

    def connect(self):
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.settimeout(self.timeout)
        sock.connect(self._path)
        self.sock = sock


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("method")
    parser.add_argument("url")
    parser.add_argument("--unix", default="")
    parser.add_argument("--token", default="")
    parser.add_argument("--body", default=None)
    parser.add_argument("--a2a", action="store_true")
    parser.add_argument("--timeout", type=float, default=15)
    parser.add_argument("--out", default="/tmp/iris-body")
    args = parser.parse_args()

    parts = urllib.parse.urlsplit(args.url)
    path = parts.path or "/"
    if parts.query:
        path += "?" + parts.query
    headers = {}
    if args.token:
        headers["Authorization"] = "Bearer " + args.token
    if args.a2a:
        headers["A2A-Version"] = "1.0"
    data = None
    if args.body is not None:
        data = args.body.encode()
        headers["Content-Type"] = "application/json"

    try:
        if args.unix:
            conn = UnixHTTPConnection(args.unix, args.timeout)
        else:
            conn = http.client.HTTPConnection(
                parts.hostname or "localhost", parts.port or 80, timeout=args.timeout
            )
        conn.request(args.method, path, body=data, headers=headers)
        resp = conn.getresponse()
        body = resp.read()
        status = resp.status
    except Exception as exc:  # 连接/超时/协议错误都当作 000
        with open(args.out, "wb") as handle:
            handle.write(str(exc).encode())
        print("000")
        return
    with open(args.out, "wb") as handle:
        handle.write(body)
    print(status)


main()
PY

http_status() { # 用法：http_status METHOD URL [选项...]；body 写到对应的 --out
  python3 /tmp/iris-http.py "$@"
}

body_of() { # 读默认 body 文件
  cat /tmp/iris-body 2>/dev/null || true
}

echo "=== 镜像内文件 ==="
ls -l /usr/libexec/irisos/ 2>&1 || true
if [ -x /usr/libexec/irisos/provision.sh ]; then
  pass "provision.sh 可执行"
else
  fail "provision.sh 不存在或不可执行：/usr/libexec/irisos/provision.sh"
fi
if [ -f /usr/libexec/irisos/irisos.toml ]; then
  pass "镜像内自带无密钥配置：/usr/libexec/irisos/irisos.toml"
  if grep -Eq '^[[:space:]]*api_key[[:space:]]*=' /usr/libexec/irisos/irisos.toml; then
    fail "/usr/libexec/irisos/irisos.toml 不应包含 api_key"
  else
    pass "/usr/libexec/irisos/irisos.toml 不含 api_key"
  fi
else
  info "镜像内没有 /usr/libexec/irisos/irisos.toml（provision 会用单元默认配置）"
fi

# 对外 HTTP 的 Bearer token：放进 iris-infer 的 StateDirectory（0600），
# 否则开启 [infer.http] 的 infer 启动时会因为读不到 token 报错。
if [ -s "$HTTP_TOKEN_FILE" ] && id iris-infer >/dev/null 2>&1; then
  install -d -o iris-infer -g iris-infer -m 0750 /var/lib/iris-infer
  install -o iris-infer -g iris-infer -m 0600 "$HTTP_TOKEN_FILE" \
    /var/lib/iris-infer/iris-infer-http-token
  check_eq "对外 HTTP token 文件权限" 600 \
    "$(stat -c '%a' /var/lib/iris-infer/iris-infer-http-token)"
else
  info "跳过安装 /var/lib/iris-infer/iris-infer-http-token（缺 token 文件或 iris-infer 用户未创建）"
fi

echo "=== provision ==="
PROVISION_ARGS=()
if [ -n "$CONFIG_FILE" ] && [ -s "$CONFIG_FILE" ]; then
  chmod 0600 "$CONFIG_FILE"
  PROVISION_ARGS+=(--config-file "$CONFIG_FILE")
else
  info "未传 --config-file：provision.sh 会用镜像内 /usr/libexec/irisos/irisos.toml"
fi
if [ -s "$SSH_KEY_FILE" ]; then
  PROVISION_ARGS+=(--ssh-key-file "$SSH_KEY_FILE")
fi
if [ -s "$API_KEY_FILE" ]; then
  chmod 0600 "$API_KEY_FILE"
  PROVISION_ARGS+=(--api-key-file "$API_KEY_FILE")
  if grep -q 'placeholder' "$API_KEY_FILE"; then
    info "API key 是占位值（模型调用会失败并标 INFO；真实 key 用 BOOTC_API_KEY_FILE 提供）"
  fi
else
  # provision.sh 没拿到 --api-key-file 时的行为：已有密文则保留并重启 infer；
  # 否则交互终端提示输入，无终端则报 FAILURES 并返回非 0。这里不做交互。
  info "未提供 --api-key-file（已有凭证时 provision 会保留旧密钥，否则报错）"
fi

if [ -x /usr/libexec/irisos/provision.sh ]; then
  /usr/libexec/irisos/provision.sh "${PROVISION_ARGS[@]}" > /tmp/provision.log 2>&1
  PROVISION_RC=$?
  cat /tmp/provision.log || true
  echo "PROVISION_RC=$PROVISION_RC"
  check_eq "provision.sh 返回码" 0 "$PROVISION_RC"
fi

echo "=== 主用户与配置权限 ==="
PRIMARY_UID=$(id -u "$PRIMARY_USER" 2>/dev/null || echo "")
if [ -n "$PRIMARY_UID" ]; then
  pass "主用户 $PRIMARY_USER 存在（uid=$PRIMARY_UID）"
  check_eq "主用户 $PRIMARY_USER 登录 shell" /usr/bin/irish \
    "$(getent passwd "$PRIMARY_USER" | cut -d: -f7)"
  # 主用户进 wheel 是 to-qcow2.sh 注入的 fixture（provision.sh 只把 break-glass 用户
  # 加进 wheel），所以这里只报 INFO：verify.sh 的 sudo -S 依赖它，但它不是产品验收标准。
  if [ "$(id -nG "$PRIMARY_USER" 2>/dev/null | tr ' ' '\n' | grep -x wheel || true)" = wheel ]; then
    info "主用户 $PRIMARY_USER 属于 wheel 组（to-qcow2.sh 注入的 fixture，verify.sh 的 sudo -S 依赖它）"
  else
    info "主用户 $PRIMARY_USER 不在 wheel 组（provision.sh 不管这个组；verify.sh 的 sudo -S 需要它）"
  fi
else
  fail "主用户 $PRIMARY_USER 不存在"
fi

ls -l /etc/irisos/irisos.toml 2>&1 || true
if [ -f /etc/irisos/irisos.toml ]; then
  check_eq "/etc/irisos/irisos.toml 权限 0600" 600 "$(stat -c '%a' /etc/irisos/irisos.toml)"
  if grep -Eq '^[[:space:]]*api_key[[:space:]]*=' /etc/irisos/irisos.toml; then
    fail "/etc/irisos/irisos.toml 不应包含 api_key"
  else
    pass "/etc/irisos/irisos.toml 不含 api_key"
  fi
else
  info "未安装 /etc/irisos/irisos.toml"
fi

echo "=== 套接字目录 ==="
ls -ld /run/iris/sockets 2>&1 || true
for _ in $(seq 1 20); do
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

if [ -n "$PRIMARY_UID" ]; then
  for unit in podman.socket iris-skill.service iris-khala.service iris-boxes.service; do
    state=$(runuser -u "$PRIMARY_USER" -- env XDG_RUNTIME_DIR="/run/user/$PRIMARY_UID" \
      systemctl --user is-active "$unit" 2>&1 || true)
    check_eq "用户服务 $unit active" active "$state"
  done
else
  fail "主用户 $PRIMARY_USER 不存在，无法检查用户服务"
fi

echo "=== 沙箱镜像归档与 boxes 自动注入 ==="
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

if [ -n "$PRIMARY_UID" ]; then
  boxes_env=$(runuser -u "$PRIMARY_USER" -- env XDG_RUNTIME_DIR="/run/user/$PRIMARY_UID" \
    systemctl --user show iris-boxes.service -p Environment 2>&1 || true)
  check_contains "iris-boxes 进程环境含 IRIS_BOXES__IMAGE_ARCHIVE" \
    "IRIS_BOXES__IMAGE_ARCHIVE=$ARCHIVE" "$boxes_env"
  # boxes 租户自动注入：渲染器默认把主用户 + iris-infer 两个 uid 授权给租户 iris。
  # 注意 systemctl 输出的 JSON 引号被转义为 \"，先删掉反斜杠再比。
  tenants=$(printf '%s' "$boxes_env" | tr -d '\\' | grep -o 'IRIS_BOXES__TENANTS=[^ ]*' || true)
  if printf '%s' "$tenants" | grep -qF "\"$PRIMARY_USER\"" \
    && printf '%s' "$tenants" | grep -qF "$PRIMARY_UID"; then
    pass "iris-boxes 已自动注入租户 $PRIMARY_USER（IRIS_BOXES__TENANTS）"
  else
    fail "iris-boxes 环境里没有租户 $PRIMARY_USER 的授权（IRIS_BOXES__TENANTS）：$tenants"
  fi
  if [ -f "$ARCHIVE" ]; then
    load_out=$(runuser -u "$PRIMARY_USER" -- env XDG_RUNTIME_DIR="/run/user/$PRIMARY_UID" \
      podman load -i "$ARCHIVE" 2>&1 || true)
    printf '%s\n' "$load_out" | tail -3
    if runuser -u "$PRIMARY_USER" -- env XDG_RUNTIME_DIR="/run/user/$PRIMARY_UID" \
      podman image exists quay.io/fedora/fedora-minimal:42; then
      pass "$PRIMARY_USER 导入归档后本地有 quay.io/fedora/fedora-minimal:42"
    else
      fail "$PRIMARY_USER 导入归档后本地没有 quay.io/fedora/fedora-minimal:42（$(printf '%s' "$load_out" | head -c 200)）"
    fi
  else
    info "缺少 $ARCHIVE，跳过 podman load 自检"
  fi
else
  info "主用户 $PRIMARY_USER 不存在，跳过 boxes 环境检查"
fi

# 对外 HTTP 未带 iris.mcp 时自动注入 boxes 工具：看 iris-infer 的渲染环境变量。
# 没写 [infer.http.boxes] 时用二进制默认（/run/iris/sockets/boxes.sock），标 INFO。
infer_env=$(systemctl show iris-infer.service -p Environment 2>&1 || true)
if printf '%s' "$infer_env" | grep -qF 'IRIS_INFER__HTTP__BOXES__SOCKET=/run/iris/sockets/boxes.sock'; then
  pass "iris-infer 对外 HTTP 自动注入 boxes（IRIS_INFER__HTTP__BOXES__SOCKET=/run/iris/sockets/boxes.sock）"
elif printf '%s' "$infer_env" | grep -qF 'IRIS_INFER__HTTP__BOXES__SOCKET'; then
  info "iris-infer 的 boxes socket 不是默认值：$(printf '%s' "$infer_env" | grep -o 'IRIS_INFER__HTTP__BOXES__SOCKET=[^ ]*' | head -1)"
else
  info "iris-infer 环境未显式写 IRIS_INFER__HTTP__BOXES__SOCKET（用二进制默认 /run/iris/sockets/boxes.sock）"
fi

echo "=== UDS ==="
code=$(http_status GET http://localhost/healthz --unix /run/iris/sockets/infer.sock)
check_eq "UDS /healthz 返回 200" 200 "$code"
http_status GET http://localhost/.well-known/agent-card.json \
  --unix /run/iris/sockets/infer.sock >/dev/null
root_card=$(body_of)
printf '%s\n' "$root_card" | head -c 400
echo
check_contains "UDS 根卡片包含 name" '"name"' "$root_card"

if [ -n "$PRIMARY_UID" ]; then
  runuser -u "$PRIMARY_USER" -- python3 /tmp/iris-http.py POST \
    http://localhost/agents/iris/jsonrpc --unix /run/iris/sockets/infer.sock \
    --out /tmp/iris-body-uds --timeout 120 --a2a \
    --body '{"jsonrpc":"2.0","id":1,"method":"SendMessage","params":{"message":{"messageId":"m1","role":"ROLE_USER","parts":[{"text":"用一句话回答：1+1等于几？"}]}}}' \
    >/dev/null 2>&1 || true
  uds_a2a=$(cat /tmp/iris-body-uds 2>/dev/null || true)
  printf '%s\n' "$uds_a2a" | head -c 900
  echo
  a2a_check "UDS A2A（主用户 $PRIMARY_USER 经套接字）" "$uds_a2a"
fi

echo "=== HTTP ==="
TOKEN=""
[ -s "$HTTP_TOKEN_FILE" ] && TOKEN=$(cat "$HTTP_TOKEN_FILE" || true)

code=$(http_status GET "$HTTP/cards")
check_eq "HTTP /cards 无 token 返回 401" 401 "$code"
code=$(http_status GET "$HTTP/cards" --token wrong)
check_eq "HTTP /cards 错误 token 返回 401" 401 "$code"
code=$(http_status GET "$HTTP/healthz")
check_eq "HTTP /healthz 返回 200" 200 "$code"

code=$(http_status GET "$HTTP/cards" --token "$TOKEN")
check_eq "HTTP GET /cards 带 token 返回 200" 200 "$code"

code=$(http_status POST "$HTTP/cards" --token "$TOKEN" \
  --body '{"id":"verify","name":"验证卡片","description":"HTTP 卡片增删改查验证"}')
case "$code" in
  200|201) pass "HTTP POST /cards 新建 verify（$code）" ;;
  *) fail "HTTP POST /cards 新建 verify：期望 200/201，实际 $code" ;;
esac

code=$(http_status GET "$HTTP/cards/verify" --token "$TOKEN")
check_eq "HTTP GET /cards/verify 返回 200" 200 "$code"
check_contains "GET /cards/verify 含卡片名" "验证卡片" "$(body_of)"

code=$(http_status PUT "$HTTP/cards/verify" --token "$TOKEN" \
  --body '{"name":"验证卡片二"}')
check_eq "HTTP PUT /cards/verify 返回 200" 200 "$code"

code=$(http_status GET "$HTTP/agents/verify/.well-known/agent-card.json" --token "$TOKEN")
check_eq "HTTP GET /agents/verify/.well-known/agent-card.json 返回 200" 200 "$code"
check_contains "卡片更新同步到 A2A agent-card" "验证卡片二" "$(body_of)"

code=$(http_status POST "$HTTP/cards" --token "$TOKEN" --body '{"id":"verify"}')
check_eq "HTTP 新建重复 id 返回 409" 409 "$code"
code=$(http_status POST "$HTTP/cards" --token "$TOKEN" --body '{"id":"Bad Id"}')
check_eq "HTTP 新建非法 id 返回 400" 400 "$code"

code=$(http_status POST "$HTTP/agents/iris/jsonrpc" --token "$TOKEN" --timeout 180 --a2a \
  --body '{"jsonrpc":"2.0","id":1,"method":"SendMessage","params":{"message":{"messageId":"m2","role":"ROLE_USER","parts":[{"text":"用一句话回答：1+1等于几？"}]}}}')
resp=$(body_of)
printf '%s\n' "$resp" | head -c 1200
echo
a2a_check "HTTP A2A 默认智能体" "$resp"

code=$(http_status POST "$HTTP/agents/verify/jsonrpc" --token "$TOKEN" --timeout 180 --a2a \
  --body '{"jsonrpc":"2.0","id":1,"method":"SendMessage","params":{"message":{"messageId":"m3","role":"ROLE_USER","parts":[{"text":"只回复 OK"}]},"metadata":{"iris.mcp":[]}}}')
resp=$(body_of)
printf '%s\n' "$resp" | head -c 900
echo
a2a_check "HTTP A2A 新建卡片 verify" "$resp"

code=$(http_status DELETE "$HTTP/cards/verify" --token "$TOKEN")
check_eq "HTTP DELETE /cards/verify 返回 204" 204 "$code"

code=$(http_status POST "$HTTP/cards" --token "$TOKEN" --body '{"id":"persist","name":"持久化"}')
case "$code" in
  200|201) pass "HTTP POST /cards 新建 persist（$code）" ;;
  *) fail "HTTP POST /cards 新建 persist：期望 200/201，实际 $code" ;;
esac

systemctl restart iris-infer.service
RESTART_RC=$?
echo "RESTART_RC=$RESTART_RC"
for _ in $(seq 1 30); do
  code=$(http_status GET "$HTTP/healthz")
  [ "$code" = 200 ] && break
  sleep 1
done
if systemctl is-active --quiet iris-infer.service; then
  pass "重启后 iris-infer.service active"
else
  fail "重启后 iris-infer.service 未 active"
fi
code=$(http_status GET "$HTTP/cards" --token "$TOKEN")
cards=$(body_of)
printf '%s\n' "$cards"
echo
check_eq "重启后 GET /cards 返回 200" 200 "$code"
check_contains "重启后卡片持久化（persist 仍在）" '"id":"persist"' "$cards"
if printf '%s' "$cards" | grep -qF '"id":"verify"'; then
  fail "重启后已删除的 verify 卡片仍存在"
else
  pass "重启后已删除的 verify 卡片不再出现"
fi

echo "=== IRISH ==="
if [ -n "$PRIMARY_UID" ]; then
  out=$(runuser -u "$PRIMARY_USER" -- /usr/bin/irish -c 'echo irish-c-ok; echo $((1+2))' 2>&1 || true)
  printf '%s\n' "$out" | head -c 400
  echo
  check_contains "irish -c 执行普通命令" "irish-c-ok" "$out"
  check_contains "irish -c 算术展开" "3" "$out"
  out=$(runuser -u "$PRIMARY_USER" -- /usr/bin/irish -p '你好' 2>&1 || true)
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
  fail "主用户 $PRIMARY_USER 不存在，无法测试 irish"
fi

echo "=== SSHD ==="
sshd_state=$(systemctl is-active sshd 2>&1 || true)
check_eq "sshd active" active "$sshd_state"
ss -ltn 2>/dev/null | grep -E ':(22|8080) ' || true

finish
