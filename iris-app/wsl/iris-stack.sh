#!/usr/bin/env bash
# iris-app 的 WSL2 后端控制脚本。
#
# 运行在 iris-app WSL 发行版内（用户 iris）；管理同机后端进程：
#   podman system service（rootless，Unix 套接字）
#   infer（对外 HTTP + 内部 UDS，自动注入 boxes 沙箱工具）
#   boxes（UDS + 对外 HTTP 固定租户 + Bearer）
#   khala（UDS 读/写 + 对外 HTTP 读/写 + Bearer）
#
# 用法：
#   iris-stack configure   # 从 stdin 读 JSON {provider:{model,base_url}, api_key?, tenant,
#                          #    boxes?:{engine?,endpoint?}}
#   iris-stack render-env  # 只生成 env 与凭据（不启动），用于验收与调试
#   iris-stack up          # 配置→拉起→等健康
#   iris-stack down        # 停掉全部后端进程
#   iris-stack up-boxes    # 只启动 podman（需要时）+ boxes（供 boxes 后端选 WSL2）
#   iris-stack status      # 列出各服务进程状态
#   iris-stack connection  # 输出连接信息 JSON（含 token，给 Windows 应用读）
#   iris-stack logs [name] # 看日志（infer/boxes/khala/podman）
#
# 密钥只写进 0600 文件（provider.key）；连接信息里的 token 只输出到 stdout，
# 由桌面端保存在内存。配置变化会记 restart.needed，下次 up 重启服务。
set -euo pipefail

STATE_DIR="${IRIS_APP_STATE_DIR:-$HOME/.local/share/iris}"
RUNTIME_DIR="${IRIS_APP_RUNTIME_DIR:-$HOME/.run}"
LOG_DIR="${IRIS_APP_LOG_DIR:-$HOME/.local/state/iris/logs}"
PODMAN_SOCK="$RUNTIME_DIR/podman/podman.sock"
BIN_DIR="${IRIS_APP_BIN_DIR:-/usr/libexec/iris}"
SANDBOX_ARCHIVE="${IRIS_APP_SANDBOX_ARCHIVE:-/usr/share/iris/boxes/sandbox-image.tar}"
DEFAULT_SANDBOX_IMAGE="quay.io/fedora/fedora-minimal:42"
INFER_PORT="${IRIS_APP_INFER_PORT:-4720}"
KHALA_READ_PORT="${IRIS_APP_KHALA_READ_PORT:-4721}"
KHALA_WRITE_PORT="${IRIS_APP_KHALA_WRITE_PORT:-4722}"
BOXES_PORT="${IRIS_APP_BOXES_PORT:-4723}"

log() { printf 'iris-stack: %s\n' "$*" >&2; }
die() { printf 'iris-stack: 错误：%s\n' "$*" >&2; exit 1; }

ensure_dirs() {
    mkdir -p "$STATE_DIR" "$STATE_DIR/env" "$RUNTIME_DIR/podman" "$LOG_DIR"
    chmod 700 "$STATE_DIR" "$RUNTIME_DIR" "$RUNTIME_DIR/podman"
}

ensure_token() { # name file
    local name="$1" file="$2"
    if [ ! -s "$file" ]; then
        ( umask 077; head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n' > "$file" )
        chmod 600 "$file"
        log "已生成 $name 凭据"
    else
        chmod 600 "$file"
    fi
}

# 从 config.json 读 MODEL / BASE_URL / TENANT / BOXES_ENGINE / BOXES_ENGINE_ENDPOINT / BOXES_IMAGE。
load_config() {
    MODEL=""
    BASE_URL=""
    TENANT="iris"
    BOXES_ENGINE="auto"
    BOXES_ENGINE_ENDPOINT=""
    BOXES_IMAGE=""
    local config="$STATE_DIR/config.json"
    if [ -f "$config" ]; then
        local values=()
        mapfile -t values < <(python3 - "$config" <<'PY'
import json, sys
path = sys.argv[1]
try:
    cfg = json.load(open(path, encoding='utf-8'))
except Exception:
    cfg = {}
provider = cfg.get('provider') or {}
boxes = cfg.get('boxes') or {}
print(provider.get('model') or '')
print(provider.get('base_url') or '')
print(cfg.get('tenant') or 'iris')
print(boxes.get('engine') or 'auto')
print(boxes.get('endpoint') or '')
print(boxes.get('image') or '')
PY
        )
        MODEL="${values[0]:-}"
        BASE_URL="${values[1]:-}"
        TENANT="${values[2]:-iris}"
        BOXES_ENGINE="${values[3]:-auto}"
        BOXES_ENGINE_ENDPOINT="${values[4]:-}"
        BOXES_IMAGE="${values[5]:-}"
    fi
    if [ -z "$TENANT" ]; then TENANT="iris"; fi
    if [ -z "$BOXES_ENGINE" ]; then BOXES_ENGINE="auto"; fi
    if [ -z "$BOXES_IMAGE" ]; then BOXES_IMAGE="$DEFAULT_SANDBOX_IMAGE"; fi
}

# 本地默认引擎端点：发行版里的 rootless podman.socket。
local_engine_endpoint() {
    printf 'unix://%s' "$PODMAN_SOCK"
}

# boxes 的引擎端点：配置了就用配置的（docker / ssh / 其他），否则用本地 podman。
boxes_engine_endpoint() {
    if [ -n "$BOXES_ENGINE_ENDPOINT" ]; then
        printf '%s' "$BOXES_ENGINE_ENDPOINT"
    else
        local_engine_endpoint
    fi
}

# 是否需要拉起发行版里的 podman.socket 服务：只在使用本地 podman 端点时需要。
uses_local_podman() {
    local endpoint
    endpoint="$(boxes_engine_endpoint)"
    [ "$endpoint" = "$(local_engine_endpoint)" ]
}

env_line() { # file key value
    local file="$1" key="$2" value="$3" escaped
    escaped="${value//\'/\'\\\'\'}"
    printf "%s='%s'\n" "$key" "$escaped" >> "$file"
}

# 把生成好的 env 临时文件与旧文件比较；变了就替换并置 ENV_CHANGED=1。
finalize_env() { # name
    local name="$1"
    local tmp="$STATE_DIR/env/$name.env.tmp"
    local dst="$STATE_DIR/env/$name.env"
    chmod 600 "$tmp"
    if [ ! -f "$dst" ] || ! cmp -s "$tmp" "$dst"; then
        mv -f "$tmp" "$dst"
        ENV_CHANGED=1
    else
        rm -f "$tmp"
    fi
}

render_env() {
    ENV_CHANGED=0
    local env_dir="$STATE_DIR/env"
    local file="$env_dir/infer.env.tmp"
    : > "$file"
    env_line "$file" IRIS_INFER__SOCKET "$STATE_DIR/infer.sock"
    env_line "$file" IRIS_INFER__DB "$STATE_DIR/infer.db"
    env_line "$file" IRIS_INFER__CARDS_DB "$STATE_DIR/cards.db"
    env_line "$file" IRIS_INFER__TASKS_DB "$STATE_DIR/tasks.db"
    env_line "$file" IRIS_INFER__HTTP__LISTEN "127.0.0.1:$INFER_PORT"
    env_line "$file" IRIS_INFER__HTTP__PUBLIC_URL "http://127.0.0.1:$INFER_PORT"
    env_line "$file" IRIS_INFER__HTTP__TOKEN_FILE "$STATE_DIR/infer.token"
    env_line "$file" IRIS_INFER__HTTP__BOXES__SOCKET "$STATE_DIR/boxes.sock"
    env_line "$file" IRIS_INFER__HTTP__BOXES__TENANT "$TENANT"
    env_line "$file" IRIS_INFER__PROVIDER__MODEL "$MODEL"
    if [ -n "$BASE_URL" ]; then
        env_line "$file" IRIS_INFER__PROVIDER__BASE_URL "$BASE_URL"
    fi
    if [ -s "$STATE_DIR/provider.key" ]; then
        env_line "$file" IRIS_INFER__PROVIDER__API_KEY_FILE "$STATE_DIR/provider.key"
    fi
    env_line "$file" IRIS_INFER__AGENTS '[{"id":"iris","name":"Iris","description":"Iris 默认桌面智能体","version":"1.0","model":"","default":true}]'
    finalize_env infer

    file="$env_dir/boxes.env.tmp"
    : > "$file"
    env_line "$file" IRIS_BOXES__SOCKET_PATH "$STATE_DIR/boxes.sock"
    env_line "$file" IRIS_BOXES__ENGINE "$BOXES_ENGINE"
    env_line "$file" IRIS_BOXES__ENGINE_ENDPOINT "$(boxes_engine_endpoint)"
    env_line "$file" IRIS_BOXES__IMAGE "$BOXES_IMAGE"
    env_line "$file" IRIS_BOXES__IMAGE_ARCHIVE "$SANDBOX_ARCHIVE"
    env_line "$file" IRIS_BOXES__WORKSPACE_ROOT "$STATE_DIR/workspaces"
    # Windows 桌面端经回环 HTTP 管理多个沙箱：Bearer 凭据 + 任意合法租户。
    env_line "$file" IRIS_BOXES__HTTP__ALLOW_ALL_TENANTS "true"
    env_line "$file" IRIS_BOXES__HTTP__LISTEN "127.0.0.1:$BOXES_PORT"
    env_line "$file" IRIS_BOXES__HTTP__TENANT "$TENANT"
    env_line "$file" IRIS_BOXES__HTTP__TOKEN_FILE "$STATE_DIR/boxes.token"
    finalize_env boxes

    file="$env_dir/khala.env.tmp"
    : > "$file"
    env_line "$file" IRIS_KHALA__SOCKET "$STATE_DIR/khala.sock"
    env_line "$file" IRIS_KHALA__DB_DIR "$STATE_DIR/khala"
    env_line "$file" IRIS_KHALA__NODE_SOCKET_DIR "$STATE_DIR/khala-nodes"
    env_line "$file" IRIS_KHALA__A2A__SOCKET "$STATE_DIR/infer.sock"
    env_line "$file" IRIS_KHALA__HTTP__LISTEN "127.0.0.1:$KHALA_READ_PORT"
    env_line "$file" IRIS_KHALA__HTTP__WRITE_LISTEN "127.0.0.1:$KHALA_WRITE_PORT"
    env_line "$file" IRIS_KHALA__HTTP__READ_TOKEN_FILE "$STATE_DIR/khala-read.token"
    env_line "$file" IRIS_KHALA__WRITE_TOKEN_FILE "$STATE_DIR/khala-write.token"
    finalize_env khala
}

cmd_configure() {
    ensure_dirs
    local incoming="$STATE_DIR/.configure.in.$$"
    ( umask 077; cat > "$incoming" )
    if ! python3 - "$STATE_DIR" "$incoming" <<'PY'
import json, os, sys
state, incoming = sys.argv[1], sys.argv[2]
try:
    with open(incoming, 'r', encoding='utf-8') as handle:
        payload = json.load(handle)
    if not isinstance(payload, dict):
        raise ValueError('顶层必须是 JSON 对象')
except Exception as error:
    print(f'iris-stack: 无法解析配置 JSON：{error}', file=sys.stderr)
    sys.exit(1)
provider = payload.get('provider') or {}
model = str(provider.get('model') or '').strip()
base_url = str(provider.get('base_url') or '').strip()
tenant = str(payload.get('tenant') or 'iris').strip() or 'iris'
boxes_in = payload.get('boxes') or {}
if not isinstance(boxes_in, dict):
    print('iris-stack: boxes 必须是 JSON 对象', file=sys.stderr)
    sys.exit(1)
boxes_engine = str(boxes_in.get('engine') or 'auto').strip() or 'auto'
boxes_endpoint = str(boxes_in.get('endpoint') or '').strip()
boxes_image = str(boxes_in.get('image') or '').strip()
config_path = os.path.join(state, 'config.json')
old = {}
if os.path.exists(config_path):
    try:
        with open(config_path, 'r', encoding='utf-8') as handle:
            old = json.load(handle)
    except Exception:
        old = {}
old_provider = old.get('provider') or {}
old_boxes = old.get('boxes') or {}
changed = (
    old_provider.get('model') != model
    or old_provider.get('base_url') != base_url
    or old.get('tenant') != tenant
    or old_boxes.get('engine', 'auto') != boxes_engine
    or old_boxes.get('endpoint', '') != boxes_endpoint
    or old_boxes.get('image', '') != boxes_image
)
new = {
    'provider': {'model': model, 'base_url': base_url},
    'tenant': tenant,
    'boxes': {'engine': boxes_engine, 'endpoint': boxes_endpoint, 'image': boxes_image},
}
temp = config_path + '.tmp'
with open(temp, 'w', encoding='utf-8') as handle:
    json.dump(new, handle, ensure_ascii=False, indent=2)
os.chmod(temp, 0o600)
os.replace(temp, config_path)
api_key = payload.get('api_key')
if isinstance(api_key, str) and api_key.strip():
    key_path = os.path.join(state, 'provider.key')
    key_temp = key_path + '.tmp'
    with open(key_temp, 'w', encoding='utf-8') as handle:
        handle.write(api_key.strip() + '\n')
    os.chmod(key_temp, 0o600)
    os.replace(key_temp, key_path)
    changed = True
if changed:
    with open(os.path.join(state, 'restart.needed'), 'w', encoding='utf-8') as handle:
        handle.write('1')
print('configured')
PY
    then
        rm -f "$incoming"
        die "写入配置失败（已清理临时文件）"
    fi
    rm -f "$incoming"
}

cmd_render_env() {
    ensure_dirs
    load_config
    [ -n "$MODEL" ] || die "未配置模型：请先在 iris-app 设置里填写模型并保存"
    ensure_token infer "$STATE_DIR/infer.token"
    ensure_token khala-read "$STATE_DIR/khala-read.token"
    ensure_token khala-write "$STATE_DIR/khala-write.token"
    ensure_token boxes "$STATE_DIR/boxes.token"
    mkdir -p "$STATE_DIR/workspaces" "$STATE_DIR/khala" "$STATE_DIR/khala-nodes"
    chmod 700 "$STATE_DIR/workspaces" "$STATE_DIR/khala" "$STATE_DIR/khala-nodes"
    render_env
    echo "env rendered (changed=$ENV_CHANGED)"
}

port_open() {
    local port="$1"
    ( exec 3<>"/dev/tcp/127.0.0.1/$port" ) 2>/dev/null
}

wait_port() { # name port
    local name="$1" port="$2"
    local i
    for i in $(seq 1 100); do
        if port_open "$port"; then return 0; fi
        sleep 0.2
    done
    die "$name 未在 127.0.0.1:$port 就绪（查看 $LOG_DIR/$name.log）"
}

start_service() { # name binary
    local name="$1" binary="$2"
    local pidfile="$RUNTIME_DIR/$name.pid"
    if [ -f "$pidfile" ]; then
        local pid
        pid="$(cat "$pidfile" 2>/dev/null || true)"
        if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
            return 0
        fi
        rm -f "$pidfile"
    fi
    local envfile="$STATE_DIR/env/$name.env"
    [ -f "$envfile" ] || die "缺少环境文件 $envfile"
    [ -x "$BIN_DIR/$binary" ] || die "缺少二进制 $BIN_DIR/$binary（rootfs 未正确构建？）"
    nohup bash -c 'set -a; . "$1"; set +a; exec "$2" serve' _ "$envfile" "$BIN_DIR/$binary" \
        >> "$LOG_DIR/$name.log" 2>&1 < /dev/null &
    echo $! > "$pidfile"
    log "已启动 $name（pid $(cat "$pidfile")）"
}

start_podman() {
    local pidfile="$RUNTIME_DIR/podman.pid"
    if [ -f "$pidfile" ]; then
        local pid
        pid="$(cat "$pidfile" 2>/dev/null || true)"
        if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
            return 0
        fi
        rm -f "$pidfile"
    fi
    export XDG_RUNTIME_DIR="$RUNTIME_DIR"
    export STORAGE_DRIVER="${STORAGE_DRIVER:-vfs}"
    nohup podman system service --time=0 "unix://$PODMAN_SOCK" \
        >> "$LOG_DIR/podman.log" 2>&1 < /dev/null &
    echo $! > "$pidfile"
    log "已启动 podman.socket 服务（pid $(cat "$pidfile")）"
    local i
    for i in $(seq 1 100); do
        if [ -S "$PODMAN_SOCK" ]; then return 0; fi
        sleep 0.2
    done
    die "podman system service 未在 $PODMAN_SOCK 上监听（查看 $LOG_DIR/podman.log）"
}

stop_all() {
    local entries=()
    local name pidfile pid
    for name in infer boxes khala podman; do
        pidfile="$RUNTIME_DIR/$name.pid"
        [ -f "$pidfile" ] || continue
        pid="$(cat "$pidfile" 2>/dev/null || true)"
        rm -f "$pidfile"
        if [ -n "$pid" ]; then
            entries+=("$name:$pid")
            kill -TERM "$pid" 2>/dev/null || true
        fi
    done
    local i entry alive
    for i in $(seq 1 30); do
        alive=0
        for entry in "${entries[@]:-}"; do
            [ -n "$entry" ] || continue
            pid="${entry#*:}"
            if kill -0 "$pid" 2>/dev/null; then alive=1; fi
        done
        [ "$alive" = 0 ] && break
        sleep 0.2
    done
    for entry in "${entries[@]:-}"; do
        [ -n "$entry" ] || continue
        pid="${entry#*:}"
        kill -KILL "$pid" 2>/dev/null || true
    done
    rm -f "$STATE_DIR"/*.sock "$STATE_DIR/khala.sock.write"
}

cmd_up() {
    ensure_dirs
    load_config
    [ -n "$MODEL" ] || die "未配置模型：请先在 iris-app 设置里填写模型并保存"
    ensure_token infer "$STATE_DIR/infer.token"
    ensure_token khala-read "$STATE_DIR/khala-read.token"
    ensure_token khala-write "$STATE_DIR/khala-write.token"
    ensure_token boxes "$STATE_DIR/boxes.token"
    mkdir -p "$STATE_DIR/workspaces" "$STATE_DIR/khala" "$STATE_DIR/khala-nodes"
    chmod 700 "$STATE_DIR/workspaces" "$STATE_DIR/khala" "$STATE_DIR/khala-nodes"
    render_env
    if [ -f "$STATE_DIR/restart.needed" ] || [ "$ENV_CHANGED" = 1 ]; then
        stop_all
        rm -f "$STATE_DIR/restart.needed"
    fi
    # 只在用本地 rootless podman 端点时拉起发行版里的 podman.socket 服务；
    # 引擎端点是 Docker（unix:// 其他路径）或 SSH（ssh://...）时由远端提供。
    if uses_local_podman; then
        start_podman
    else
        log "boxes 引擎端点为 $(boxes_engine_endpoint)（engine=$BOXES_ENGINE），不启动本地 podman"
    fi
    start_service infer infer
    start_service boxes boxes
    start_service khala khala
    wait_port infer "$INFER_PORT"
    wait_port boxes "$BOXES_PORT"
    wait_port khala "$KHALA_READ_PORT"
    wait_port khala "$KHALA_WRITE_PORT"
    echo "后端已启动：infer=127.0.0.1:$INFER_PORT khala=127.0.0.1:$KHALA_READ_PORT/$KHALA_WRITE_PORT boxes=127.0.0.1:$BOXES_PORT 租户=$TENANT"
}

cmd_down() {
    stop_all
    echo "后端已停止"
}

# 只把发行版里的 boxes 拉起（不要求模型、不动 infer/khala）。
cmd_up_boxes() {
    ensure_dirs
    load_config
    ensure_token boxes "$STATE_DIR/boxes.token"
    mkdir -p "$STATE_DIR/workspaces" "$STATE_DIR/khala" "$STATE_DIR/khala-nodes"
    chmod 700 "$STATE_DIR/workspaces" "$STATE_DIR/khala" "$STATE_DIR/khala-nodes"
    render_env
    if uses_local_podman; then
        start_podman
    else
        log "boxes 引擎端点为 $(boxes_engine_endpoint)（engine=$BOXES_ENGINE），不启动本地 podman"
    fi
    start_service boxes boxes
    wait_port boxes "$BOXES_PORT"
    echo "boxes 已启动：127.0.0.1:$BOXES_PORT 租户=$TENANT"
}

cmd_status() {
    local name pidfile pid alive
    for name in infer boxes khala podman; do
        pidfile="$RUNTIME_DIR/$name.pid"
        if [ -f "$pidfile" ]; then
            pid="$(cat "$pidfile" 2>/dev/null || true)"
            if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
                printf '%s: running (pid %s)\n' "$name" "$pid"
                continue
            fi
        fi
        printf '%s: stopped\n' "$name"
    done
}

cmd_connection() {
    python3 - "$STATE_DIR" "$INFER_PORT" "$KHALA_READ_PORT" "$KHALA_WRITE_PORT" "$BOXES_PORT" <<'PY'
import json, os, sys
state = sys.argv[1]
infer_port, khala_read_port, khala_write_port, boxes_port = sys.argv[2:6]
def read_text(name):
    path = os.path.join(state, name)
    try:
        text = open(path, encoding='utf-8').read().strip()
        return text or None
    except Exception:
        return None
config = {}
try:
    config = json.load(open(os.path.join(state, 'config.json'), encoding='utf-8'))
except Exception:
    pass
tenant = str(config.get('tenant') or 'iris')
out = {
    'infer_url': f'http://127.0.0.1:{infer_port}',
    'infer_token': read_text('infer.token'),
    'khala_read_url': f'http://127.0.0.1:{khala_read_port}/mcp',
    'khala_read_token': read_text('khala-read.token'),
    'khala_write_url': f'http://127.0.0.1:{khala_write_port}/mcp',
    'khala_write_token': read_text('khala-write.token'),
    'boxes_url': f'http://127.0.0.1:{boxes_port}/tenants/{tenant}/mcp',
    'boxes_token': read_text('boxes.token'),
    'boxes_tenant': tenant,
}
print(json.dumps(out))
PY
}

cmd_logs() {
    local name="${1:-}"
    if [ -n "$name" ]; then
        [ -f "$LOG_DIR/$name.log" ] || die "没有日志 $LOG_DIR/$name.log"
        tail -n 100 "$LOG_DIR/$name.log"
        return 0
    fi
    local file
    for file in "$LOG_DIR"/*.log; do
        [ -f "$file" ] || continue
        printf '==> %s <==\n' "$file"
        tail -n 40 "$file"
    done
}

usage() {
    cat >&2 <<'EOF'
用法：iris-stack <configure|render-env|up|up-boxes|down|status|connection|logs [name]>
EOF
}

case "${1:-}" in
    configure) shift; cmd_configure "$@" ;;
    render-env) shift; cmd_render_env "$@" ;;
    up) shift; cmd_up "$@" ;;
    up-boxes) shift; cmd_up_boxes "$@" ;;
    down) shift; cmd_down "$@" ;;
    status) shift; cmd_status "$@" ;;
    connection) shift; cmd_connection "$@" ;;
    logs) shift; cmd_logs "$@" ;;
    *) usage; exit 2 ;;
esac
