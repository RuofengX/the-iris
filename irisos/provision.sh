#!/usr/bin/env bash
# irisOS 首次启动 provisioning。
#
# 在已启动的 irisOS 上以 root 运行；幂等，可反复执行：
#   sudo /usr/libexec/irisos/provision.sh [选项]
#
# 服务的配置来自 irisos.toml（默认 /usr/libexec/irisos/irisos.toml，或
# --config-file 指定）。本脚本调用 /usr/libexec/irisos/render-config.py 把
# irisos.toml 渲染成各单元 /etc/systemd/.../10-config.conf 与 irish 的
# /etc/profile.d/60-iris-irish.sh；没有 irisos.toml 时退回旧的内置默认行为。
# 脚本还写两类机器本地内容：
#   - provider API key 的加密凭证 /var/lib/iris/credstore/iris-infer-api-key
#     （systemd encrypted credential，只有 iris-infer.service 读得到）；
#   - 旧的含数字 uid 的 systemd drop-in（仅在无 irisos.toml 时使用）。
# 本机 A2A 客户端经 /run/iris/sockets/infer.sock 接入；infer 对 UDS 不做鉴权
# （能访问该套接字的 iris-services 组内进程都可用），不生成 A2A token、不写
# /etc/iris/*.env；常驻密钥只有 provider API key 与可选的 khala 写端点 token
# （boxes 的租户授权仍按连接方 SO_PEERCRED uid 判定，由 IRIS_BOXES__TENANTS 配置）。
# 若 irisos.toml 的 [khala].write_token_file 配了路径，本脚本会在文件不存在时生成随机写凭据
# （主用户 0600，不覆盖已有文件、不打印内容）；没配就跳过（写端点不鉴权）。
# 本脚本做的事：
#   1. 应用 sysusers，确认 iris-infer 系统用户、iris-services 组与
#      /var/lib/iris/credstore；
#   2. 创建/修正主用户 iris 与 root 的登录 shell 为 /usr/bin/irish；break-glass
#      管理员 iris-admin 保留 /bin/bash（wheel 组），作为 irish 出问题时的退路；
#   3. 确认 /etc/shells 含 /usr/bin/irish；
#   4. 删掉旧版留下的 A2A token/环境文件（幂等，见 LEGACY_A2A_FILES）；
#   5. 写 systemd drop-in：iris-infer 依赖用户管理器（10-user-manager.conf），
#      再从 irisos.toml 渲染各服务配置并 systemctl daemon-reload；
#   6. 从 irisos.toml 渲染各服务 /etc/systemd/.../10-config.conf 与 irish
#      的 /etc/profile.d/60-iris-irish.sh（无 irisos.toml 时退回旧 uid drop-in）；
#   7. 按 [khala].write_token_file 生成写凭据文件（仅文件不存在时；主用户 0600）；
#   8. 开启 iris 的 linger，并在用户管理器 daemon-reload 后启用用户级
#      podman.socket、iris-skill、iris-khala、iris-boxes；
#   9. 把 provider API key 用 systemd-creds 加密写入
#      /var/lib/iris/credstore/iris-infer-api-key（root:root 0600）并重启
#      iris-infer.service；
#   10. 可选安装 SSH 公钥（--ssh-key-file），最后打印验收命令。
#
# 不把密钥写入日志、镜像或命令行参数；密钥经文件或终端读入后直接管道给
# systemd-creds。不要用 `bash -x` 运行本脚本。

set -euo pipefail

PRIMARY_USER="${PRIMARY_USER:-iris}"
BREAKGLASS_USER="${BREAKGLASS_USER:-iris-admin}"
IRISH_BIN="/usr/bin/irish"
IRIS_INFER_USER="iris-infer"
CRED_NAME="iris-infer-api-key"
CRED_DIR="/var/lib/iris/credstore"
CRED_PATH="${CRED_DIR}/${CRED_NAME}"
INFER_UNIT="iris-infer.service"
INFER_DROPIN_DIR="/etc/systemd/system/${INFER_UNIT}.d"
BOXES_DROPIN_DIR="/etc/systemd/user/iris-boxes.service.d"
IRISOS_LIBEXEC="/usr/libexec/irisos"
BUNDLED_CONFIG_FILE="${IRISOS_LIBEXEC}/irisos.toml"
LOCAL_CONFIG_DIR="/etc/irisos"
LOCAL_CONFIG_FILE="${LOCAL_CONFIG_DIR}/irisos.toml"
RENDER_CONFIG="${IRISOS_LIBEXEC}/render-config.py"
CONFIG_FILE=""
# 旧版（bearer token 接线）留下的文件：每次运行都删掉，幂等。
LEGACY_A2A_FILES=(
    /etc/iris/a2a-token
    /etc/iris/a2a.env
    /etc/iris/boxes.env
    /etc/profile.d/iris-a2a.sh
    /var/lib/iris/credstore/iris-infer-client-iris
)
PODMAN_SOCKET="podman.socket"
USER_UNITS=(iris-skill.service iris-khala.service iris-boxes.service)
FAILURES=0
PRIMARY_UID=""

log() { printf '[irisos-provision] %s\n' "$*"; }
warn() { printf '[irisos-provision] 警告：%s\n' "$*" >&2; }
die() { printf '[irisos-provision] 错误：%s\n' "$*" >&2; exit 1; }

usage() {
    cat <<'EOF'
用法：provision.sh [选项]

在已启动的 irisOS 上以 root 运行（幂等，可重复执行）。

服务的配置来自 irisos.toml（默认 /usr/libexec/irisos/irisos.toml，或本脚本
的 --config-file）；本脚本把它渲染成 systemd drop-in，并写 provider API key
的加密凭证。变量表见仓库里的 docs/design/config.md。

选项：
  --config-file <path>   安装并应用 irisos.toml（剥离 api_key 后保存到
                         /etc/irisos/irisos.toml，渲染各单元
                         drop-in 与 irish 的 profile 环境脚本）；不给时
                         若 /usr/libexec/irisos/irisos.toml 存在则用它。
                         配置里 [khala].write_token_file 指向的文件不存在时，
                         自动生成随机写凭据（主用户 0600；不覆盖、不打印）。
  --api-key-file <path>  从文件读取 provider API key（去掉行尾 CR/LF），加密写入
                         /var/lib/iris/credstore/iris-infer-api-key 并重启
                         iris-infer.service。未提供时：若密文已存在则保留并重启
                         infer；否则在交互终端提示输入；无终端则报错并给出命令。
                         轮换密钥时再次提供本参数。
  --ssh-key-file <path>  把 OpenSSH 公钥（可多行）幂等写入主用户与 break-glass
                         用户的 ~/.ssh/authorized_keys。
  -h, --help             显示本帮助。

环境变量覆盖（可选）：
  PRIMARY_USER=iris  BREAKGLASS_USER=iris-admin
  IRIS_SUBID_START=524288  IRIS_SUBID_COUNT=65536
EOF
}

API_KEY_FILE=""
CONFIG_API_KEY=""
SSH_KEY_FILE=""

while [ "$#" -gt 0 ]; do
    case "$1" in
        --config-file)
            [ "$#" -ge 2 ] || die "--config-file 需要文件路径"
            CONFIG_FILE="$2"
            shift 2
            ;;
        --api-key-file)
            [ "$#" -ge 2 ] || die "--api-key-file 需要文件路径"
            API_KEY_FILE="$2"
            shift 2
            ;;
        --ssh-key-file)
            [ "$#" -ge 2 ] || die "--ssh-key-file 需要文件路径"
            SSH_KEY_FILE="$2"
            shift 2
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            die "未知参数：$1（使用 --help 查看用法）"
            ;;
    esac
done

[ "$(id -u)" -eq 0 ] || die "请以 root 运行（例如：sudo $0）"
[ -d /run/systemd/system ] || die "未检测到运行中的 systemd；请在已启动的 irisOS 上运行，不要在镜像构建容器里执行"

for cmd in useradd usermod loginctl runuser systemctl systemd-creds getent install id grep env od tr stat; do
    command -v "$cmd" >/dev/null 2>&1 || die "缺少命令：$cmd"
done

[ -x "$IRISH_BIN" ] || die "$IRISH_BIN 不存在或不可执行；当前镜像未包含 irish 二进制"
[ -n "$PRIMARY_USER" ] && [ -n "$BREAKGLASS_USER" ] || die "用户名不能为空"
[ "$PRIMARY_USER" != "$BREAKGLASS_USER" ] || die "主用户与 break-glass 用户不能同名：$PRIMARY_USER"

if [ -n "$SSH_KEY_FILE" ]; then
    [ -f "$SSH_KEY_FILE" ] && [ -r "$SSH_KEY_FILE" ] || die "SSH 公钥文件不存在或不可读：$SSH_KEY_FILE"
fi
if [ -n "$API_KEY_FILE" ]; then
    [ -f "$API_KEY_FILE" ] && [ -r "$API_KEY_FILE" ] || die "API key 文件不存在或不可读：$API_KEY_FILE"
fi
if [ -n "$CONFIG_FILE" ]; then
    [ -f "$CONFIG_FILE" ] && [ -r "$CONFIG_FILE" ] || die "配置文件不存在或不可读：$CONFIG_FILE"
fi

prepare_config() {
    # 来源优先级：--config-file > 上一次安装的 /etc/irisos/irisos.toml >
    # 镜像里烘焙的 /usr/libexec/irisos/irisos.toml（/usr 在 bootc 上只读）。
    if [ -z "$CONFIG_FILE" ] && [ -f "$LOCAL_CONFIG_FILE" ]; then
        CONFIG_FILE="$LOCAL_CONFIG_FILE"
    fi
    if [ -z "$CONFIG_FILE" ] && [ -f "$BUNDLED_CONFIG_FILE" ]; then
        CONFIG_FILE="$BUNDLED_CONFIG_FILE"
    fi
    if [ -z "$CONFIG_FILE" ]; then
        log "未提供 irisos.toml，使用单元内置默认配置"
        return
    fi
    command -v python3 >/dev/null 2>&1 || die "使用 irisos.toml 需要 python3"
    [ -f "$RENDER_CONFIG" ] || die "缺少配置渲染脚本：$RENDER_CONFIG"

    # 如果 irisos.toml 里填了 provider.api_key，先读进内存留给 inject_api_key；
    # 随后剥离密钥落盘，确保 /etc/irisos/irisos.toml 不含密钥（权限 0600）。
    CONFIG_API_KEY=$(python3 -c 'import sys, tomllib; d=tomllib.load(open(sys.argv[1], "rb")); print(d.get("provider", {}).get("api_key", ""), end="")' "$CONFIG_FILE" 2>/dev/null || true)
    local tmp
    tmp=$(mktemp) || die "创建临时文件失败"
    if ! python3 "$RENDER_CONFIG" --config "$CONFIG_FILE" --strip-secrets "$tmp"; then
        rm -f "$tmp"
        die "irisos.toml 校验失败：$CONFIG_FILE"
    fi
    install -d -m 0755 "$LOCAL_CONFIG_DIR" || { rm -f "$tmp"; die "创建 $LOCAL_CONFIG_DIR 失败"; }
    # 0600：无密钥副本也不给其他用户读（里面可能有内网地址、MCP 拓扑等信息）。
    install -m 0600 "$tmp" "$LOCAL_CONFIG_FILE" || { rm -f "$tmp"; die "保存配置到 $LOCAL_CONFIG_FILE 失败"; }
    rm -f "$tmp"
    CONFIG_FILE="$LOCAL_CONFIG_FILE"
    log "已安装无密钥副本 $CONFIG_FILE 并校验通过"
}

ensure_shells_entry() {
    if [ ! -e /etc/shells ]; then
        install -m 0644 /dev/null /etc/shells
    fi
    if grep -qxF "$IRISH_BIN" /etc/shells; then
        log "/etc/shells 已包含 $IRISH_BIN"
    else
        printf '%s\n' "$IRISH_BIN" >> /etc/shells
        log "已把 $IRISH_BIN 加入 /etc/shells"
    fi
}

ensure_sysusers_and_dirs() {
    if command -v systemd-sysusers >/dev/null 2>&1; then
        systemd-sysusers || die "systemd-sysusers 失败；请检查 /usr/lib/sysusers.d/iris.conf"
    else
        warn "未找到 systemd-sysusers，跳过显式应用（依赖启动时已创建 iris-infer）"
    fi
    if ! id "$IRIS_INFER_USER" >/dev/null 2>&1; then
        die "系统用户 $IRIS_INFER_USER 不存在；请检查 /usr/lib/sysusers.d/iris.conf 与 systemd-sysusers.service"
    fi
    log "系统用户 $IRIS_INFER_USER 已就绪"

    # 共享组与 socket 目录：infer 与用户 MCP 服务都加入 iris-services。
    if ! getent group iris-services >/dev/null 2>&1; then
        die "iris-services 组不存在；请检查 /usr/lib/sysusers.d/iris.conf"
    fi
    if ! id "$IRIS_INFER_USER" | grep -q "iris-services"; then
        usermod -aG iris-services "$IRIS_INFER_USER" || die "把 $IRIS_INFER_USER 加入 iris-services 失败"
    fi
    usermod -aG iris-services "$PRIMARY_USER" || die "把 $PRIMARY_USER 加入 iris-services 失败"
    install -d -m 3775 -o root -g iris-services /run/iris/sockets
    # install -d 对已存在的目录不改属主/权限，稳妥起见再 chown + chmod 一次
    # （setgid + sticky + 组可写；sticky 阻止同组进程删除/顶替别人的套接字）。
    chown root:iris-services /run/iris/sockets
    chmod 3775 /run/iris/sockets
    log "跨服务 socket 目录 /run/iris/sockets 已就绪（root:iris-services，3775 setgid+sticky）"

    install -d -m 0755 -o root -g root /var/lib/iris
    chown root:root /var/lib/iris
    chmod 0755 /var/lib/iris
    install -d -m 0700 -o root -g root "$CRED_DIR"
    chown root:root "$CRED_DIR"
    chmod 0700 "$CRED_DIR"
    log "凭证目录 $CRED_DIR 已就绪（root:root 0700）"
}

ensure_subids() {
    local user="$1"
    local start="${IRIS_SUBID_START:-524288}"
    local count="${IRIS_SUBID_COUNT:-65536}"
    local end=$((start + count - 1))

    [ -e /etc/subuid ] || { : > /etc/subuid; chmod 0644 /etc/subuid; }
    [ -e /etc/subgid ] || { : > /etc/subgid; chmod 0644 /etc/subgid; }

    if grep -q "^${user}:" /etc/subuid; then
        log "用户 $user 已有 /etc/subuid 条目"
    else
        if ! usermod --add-subuids "${start}-${end}" "$user"; then
            die "给 $user 添加 subuid 失败；范围 ${start}-${end} 可能与已有条目冲突，请手动执行 usermod --add-subuids FIRST-LAST $user"
        fi
        log "已为用户 $user 添加 /etc/subuid 范围 ${start}-${end}"
    fi

    if grep -q "^${user}:" /etc/subgid; then
        log "用户 $user 已有 /etc/subgid 条目"
    else
        if ! usermod --add-subgids "${start}-${end}" "$user"; then
            die "给 $user 添加 subgid 失败；范围 ${start}-${end} 可能与已有条目冲突，请手动执行 usermod --add-subgids FIRST-LAST $user"
        fi
        log "已为用户 $user 添加 /etc/subgid 范围 ${start}-${end}"
    fi
}

ensure_primary_user() {
    if id "$PRIMARY_USER" >/dev/null 2>&1; then
        local current_shell
        current_shell=$(getent passwd "$PRIMARY_USER" | cut -d: -f7)
        if [ "$current_shell" != "$IRISH_BIN" ]; then
            usermod -s "$IRISH_BIN" "$PRIMARY_USER" || die "修改主用户 $PRIMARY_USER 的登录 shell 失败"
            log "已把主用户 $PRIMARY_USER 的登录 shell 改为 $IRISH_BIN（原为 ${current_shell:-空}）"
        else
            log "主用户 $PRIMARY_USER 已存在，登录 shell 为 $IRISH_BIN"
        fi
    else
        useradd -m -s "$IRISH_BIN" "$PRIMARY_USER" || die "创建主用户 $PRIMARY_USER 失败"
        log "已创建主用户 $PRIMARY_USER（登录 shell $IRISH_BIN）"
    fi
    ensure_subids "$PRIMARY_USER"
}

# 主用户的 ~/.agents 目录：skill/khala/boxes 的数据库、技能与工作区都在它下面，
# 用户单元里的 ProtectSystem=strict 只靠 ReadWritePaths=%h/.agents 放开写权限；
# 目录不存在时服务自己创建会被只读根文件系统挡住，所以 provisioning 先建好。
ensure_primary_agents_dir() {
    local home
    home=$(getent passwd "$PRIMARY_USER" | cut -d: -f6)
    [ -n "$home" ] || die "无法取得用户 $PRIMARY_USER 的家目录"
    install -d -m 0755 -o "$PRIMARY_USER" -g "$PRIMARY_USER" "$home/.agents"
    chown "$PRIMARY_USER:$PRIMARY_USER" "$home/.agents"
    log "主用户目录 $home/.agents 已就绪（$PRIMARY_USER:$PRIMARY_USER）"
}

# 节点作用域套接字目录：owner（主用户）可读写建套接字，组 iris-services 只可穿过、
# 不可列目录，避免组内进程（iris-infer 及其子进程）枚举文件名里的 attempt token；
# infer 仍可按 khala 给出的已知具体路径连接。khala 每次尝试也会按同样权限修正。
ensure_khala_node_socket_dir() {
    install -d -m 2710 -o "$PRIMARY_USER" -g iris-services /run/iris/sockets/khala-nodes
    chown "$PRIMARY_USER":iris-services /run/iris/sockets/khala-nodes
    chmod 2710 /run/iris/sockets/khala-nodes
    log "节点套接字目录 /run/iris/sockets/khala-nodes 已就绪（$PRIMARY_USER:iris-services，2710）"
}

ensure_breakglass_user() {
    if id "$BREAKGLASS_USER" >/dev/null 2>&1; then
        local current_shell
        current_shell=$(getent passwd "$BREAKGLASS_USER" | cut -d: -f7)
        if [ "$current_shell" != "/bin/bash" ]; then
            usermod -s /bin/bash "$BREAKGLASS_USER" || die "修改 break-glass 用户 $BREAKGLASS_USER 的登录 shell 失败"
            log "已把 break-glass 用户 $BREAKGLASS_USER 的登录 shell 改为 /bin/bash"
        else
            log "break-glass 用户 $BREAKGLASS_USER 已存在，登录 shell 为 /bin/bash"
        fi
    else
        useradd -m -s /bin/bash "$BREAKGLASS_USER" || die "创建 break-glass 用户 $BREAKGLASS_USER 失败"
        log "已创建 break-glass 管理员 $BREAKGLASS_USER（登录 shell /bin/bash）"
    fi
    if getent group wheel >/dev/null 2>&1; then
        usermod -aG wheel "$BREAKGLASS_USER" || die "把 $BREAKGLASS_USER 加入 wheel 组失败"
        log "已确保 $BREAKGLASS_USER 属于 wheel 组"
    else
        warn "系统没有 wheel 组，未把 $BREAKGLASS_USER 加入管理员组；请手动配置 sudo"
    fi
}

ensure_root_shell() {
    local shell
    shell=$(getent passwd root | cut -d: -f7)
    if [ "$shell" != "$IRISH_BIN" ]; then
        usermod -s "$IRISH_BIN" root || die "修改 root 的登录 shell 失败"
        log "已把 root 的登录 shell 改为 $IRISH_BIN（原为 ${shell:-空}）"
    else
        log "root 登录 shell 为 $IRISH_BIN"
    fi
}

install_ssh_key_for() {
    local user="$1"
    local home
    home=$(getent passwd "$user" | cut -d: -f6)
    [ -n "$home" ] || die "无法取得用户 $user 的家目录"

    install -d -m 0700 -o "$user" -g "$user" "$home/.ssh"
    local auth="$home/.ssh/authorized_keys"
    touch "$auth"
    chown "$user:$user" "$auth"
    chmod 0600 "$auth"

    local line
    while IFS= read -r line || [ -n "$line" ]; do
        if [ -z "${line//[[:space:]]/}" ]; then
            continue
        fi
        case "$line" in
            \#*) continue ;;
        esac
        if grep -qxF -- "$line" "$auth"; then
            continue
        fi
        printf '%s\n' "$line" >> "$auth"
    done < "$SSH_KEY_FILE"

    chown "$user:$user" "$auth"
    chmod 0600 "$auth"
    if command -v restorecon >/dev/null 2>&1; then
        restorecon -R "$home/.ssh" || warn "restorecon $home/.ssh 失败；请检查 SELinux 上下文"
    fi
    log "已确保 $user 的 authorized_keys 包含指定公钥（内容不打印）"
}

run_as_primary() {
    local home
    home=$(getent passwd "$PRIMARY_USER" | cut -d: -f6)
    runuser -u "$PRIMARY_USER" -- env \
        HOME="$home" \
        USER="$PRIMARY_USER" \
        LOGNAME="$PRIMARY_USER" \
        XDG_RUNTIME_DIR="/run/user/${PRIMARY_UID}" \
        DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/${PRIMARY_UID}/bus" \
        "$@"
}

# 删掉旧版留下的 A2A token/环境文件（幂等）。
#
# 旧版用 bearer token 把 irish/khala 接到 infer，provision 会写
# /etc/iris/a2a-token、/etc/iris/a2a.env、/etc/iris/boxes.env、
# /etc/profile.d/iris-a2a.sh 与 /var/lib/iris/credstore/iris-infer-client-iris。
# 现在本机客户端走 /run/iris/sockets/infer.sock（免鉴权），这些文件都不该再
# 存在（token 落盘本身就是审计/快照隐患），所以重跑时一律清掉。
cleanup_legacy_a2a_files() {
    local f removed=0
    for f in "${LEGACY_A2A_FILES[@]}"; do
        if [ -e "$f" ] || [ -L "$f" ]; then
            if rm -f "$f"; then
                log "已删除旧版 A2A 文件：$f"
                removed=$((removed + 1))
            else
                warn "删除旧版 A2A 文件失败：$f"
                FAILURES=$((FAILURES + 1))
            fi
        fi
    done
    if [ "$removed" -gt 0 ]; then
        rmdir /etc/iris 2>/dev/null || true
    fi
}

# 写 iris-infer 的系统级 drop-in 并 daemon-reload。
#
# - 10-user-manager.conf：把 iris-infer 挂到 iris 用户的 systemd 用户管理器上。
#   systemd 的 system 与 user 是两套单元图，系统单元不能 After= 用户单元；所以
#   写 drop-in 让它依赖系统单元 user@<uid>.service。
# - 有 irisos.toml 时：调用 render-config.py 写 10-config.conf（infer/boxes/
#   skill/khala 与 irish profile），并删除旧的 20-local-client.conf。
# - 没有 irisos.toml 时：不做 infer 渲染；旧 20-local-client.conf 会删除。
#
# uid 从系统解析，不写死数字（root 恒为 0）。要在 inject_api_key 重启 infer
# 之前落盘并 reload。
write_infer_dropins() {
    local primary_uid infer_uid breakglass_uid
    primary_uid=$(id -u "$PRIMARY_USER") || die "取 $PRIMARY_USER 的 uid 失败"
    infer_uid=$(id -u "$IRIS_INFER_USER") || die "取 $IRIS_INFER_USER 的 uid 失败"
    breakglass_uid=$(id -u "$BREAKGLASS_USER") || die "取 $BREAKGLASS_USER 的 uid 失败"

    install -d -m 0755 "$INFER_DROPIN_DIR" || die "创建 $INFER_DROPIN_DIR 失败"

    local user_manager_dropin="$INFER_DROPIN_DIR/10-user-manager.conf"
    cat > "$user_manager_dropin" <<EOF || die "写 $user_manager_dropin 失败"
# 由 provision.sh 生成：$INFER_UNIT 依赖 $PRIMARY_USER（uid ${primary_uid}）的用户管理器。
[Unit]
After=user@${primary_uid}.service
Wants=user@${primary_uid}.service
EOF
    chmod 0644 "$user_manager_dropin"
    log "已写 $user_manager_dropin：$INFER_UNIT 依赖 user@${primary_uid}.service"

    # 旧版按 uid 白名单的 drop-in 已废弃（infer 只监听 UDS、不做鉴权）。
    rm -f "$INFER_DROPIN_DIR/20-local-client.conf"
    if [ -n "$CONFIG_FILE" ]; then
        python3 "$RENDER_CONFIG" --config "$CONFIG_FILE" --root / \
            --primary-user "$PRIMARY_USER" --primary-uid "$primary_uid" \
            --breakglass-user "$BREAKGLASS_USER" --breakglass-uid "$breakglass_uid" \
            --infer-uid "$infer_uid" || die "渲染 irisos.toml 配置失败"
        log "已从 $CONFIG_FILE 渲染 systemd 配置 drop-in 与 irish profile 环境脚本"
    fi

    if ! systemctl daemon-reload; then
        die "systemctl daemon-reload 失败"
    fi
}

# khala 写端点凭据文件：只在已安装的 irisos.toml 里 [khala].write_token_file 配了
# 路径时处理（与 render-config.py 同一个配置来源，不去解析 systemd 引号转义后的
# drop-in；手改 drop-in 不属于支持路径）。行为：
# - 文件不存在：用 /dev/urandom 生成 32 字节随机 token 的十六进制串（64 字符，无
#   空白），属主主用户（khala 以主用户运行）、权限 0600，mv -n 原子落盘，绝不覆盖
#   同时出现的已有文件；token 值不打印、不进环境变量。
# - 文件已存在：不覆盖内容、不打印内容；只把属主修正为主用户、把不在 0600/0400 的
#   权限收到 0600（已是 0400 就保留），让 khala 能读。空文件或非普通文件只告警并
#   计入失败，不自动替换。
# - 没配路径：跳过，写端点保持不鉴权（向前兼容，khala 启动打印警告）。
ensure_khala_write_token() {
    if [ -z "$CONFIG_FILE" ]; then
        return
    fi
    local raw
    raw=$(python3 -c 'import sys, tomllib; d=tomllib.load(open(sys.argv[1], "rb")); v=d.get("khala", {}).get("write_token_file", ""); print(v.strip() if isinstance(v, str) else "", end="")' "$CONFIG_FILE" 2>/dev/null || true)
    if [ -z "$raw" ]; then
        log "irisos.toml 未配置 [khala].write_token_file；写端点不鉴权（向前兼容）"
        return
    fi
    local primary_home token_file
    primary_home=$(getent passwd "$PRIMARY_USER" | cut -d: -f6)
    [ -n "$primary_home" ] || die "无法取得用户 $PRIMARY_USER 的家目录"
    token_file="$raw"
    case "$token_file" in
        "~") token_file="$primary_home" ;;
        "~/"*) token_file="${primary_home}/${token_file#\~/}" ;;
    esac
    case "$token_file" in
        /*) ;;
        *)
            warn "khala.write_token_file 必须是绝对路径或 ~ 开头：$raw；未生成写凭据文件"
            FAILURES=$((FAILURES + 1))
            return
            ;;
    esac
    local dir="${token_file%/*}"
    [ -n "$dir" ] || dir="/"

    if [ -e "$token_file" ] || [ -L "$token_file" ]; then
        if [ -L "$token_file" ] || [ ! -f "$token_file" ]; then
            warn "写凭据文件 $token_file 不是普通文件（不能是符号链接或目录）；khala 会拒绝启动，请人工处理"
            FAILURES=$((FAILURES + 1))
            return
        fi
        local owner mode
        owner=$(stat -c '%U' "$token_file" 2>/dev/null || true)
        if [ "$owner" != "$PRIMARY_USER" ]; then
            if chown "$PRIMARY_USER:$PRIMARY_USER" "$token_file"; then
                log "已把写凭据文件属主改为 $PRIMARY_USER:$PRIMARY_USER（内容不变）：$token_file"
            else
                warn "修改写凭据文件属主失败：$token_file"
                FAILURES=$((FAILURES + 1))
            fi
        fi
        mode=$(stat -c '%a' "$token_file" 2>/dev/null || true)
        case "$mode" in
            600|400) ;;
            *)
                if chmod 0600 "$token_file"; then
                    log "已把写凭据文件权限改为 0600（内容不变）：$token_file"
                else
                    warn "修改写凭据文件权限失败：$token_file"
                    FAILURES=$((FAILURES + 1))
                fi
                ;;
        esac
        if [ ! -s "$token_file" ]; then
            warn "写凭据文件为空：$token_file；khala 会拒绝启动，请删除后重跑本脚本以重新生成"
            FAILURES=$((FAILURES + 1))
        else
            log "已存在写凭据文件 $token_file；保留现有 token（轮换：替换或删除后重跑本脚本并重启 iris-khala.service）"
        fi
        return
    fi

    if [ ! -d "$dir" ]; then
        if ! install -d -m 0700 -o "$PRIMARY_USER" -g "$PRIMARY_USER" "$dir"; then
            warn "创建写凭据目录失败：$dir；未生成写凭据文件"
            FAILURES=$((FAILURES + 1))
            return
        fi
        log "已创建写凭据目录 $dir（$PRIMARY_USER:$PRIMARY_USER 0700）"
    fi

    local token tmp
    token=$(od -An -tx1 -N32 /dev/urandom | tr -d ' \n')
    if [ -z "$token" ]; then
        warn "生成随机写凭据失败（/dev/urandom）；未生成写凭据文件"
        FAILURES=$((FAILURES + 1))
        return
    fi
    tmp="${token_file}.tmp.$$"
    rm -f "$tmp"
    if ! ( umask 077; printf '%s\n' "$token" > "$tmp" ); then
        unset token
        rm -f "$tmp"
        warn "写入写凭据临时文件失败：$tmp"
        FAILURES=$((FAILURES + 1))
        return
    fi
    unset token
    if ! chown "$PRIMARY_USER:$PRIMARY_USER" "$tmp" || ! chmod 0600 "$tmp"; then
        rm -f "$tmp"
        warn "设置写凭据文件属主/权限失败：$token_file；未生成写凭据文件"
        FAILURES=$((FAILURES + 1))
        return
    fi
    if ! mv -n "$tmp" "$token_file"; then
        rm -f "$tmp"
        warn "写入写凭据文件失败：$token_file"
        FAILURES=$((FAILURES + 1))
        return
    fi
    if [ -e "$tmp" ]; then
        # mv -n 在目标已存在时不覆盖，删掉本次临时文件，保留现有文件。
        rm -f "$tmp"
        log "写凭据文件 $token_file 已存在；保留现有文件（不覆盖）"
        return
    fi
    if command -v restorecon >/dev/null 2>&1; then
        restorecon "$token_file" >/dev/null 2>&1 || warn "restorecon $token_file 失败；请检查 SELinux 上下文"
    fi
    log "已生成 khala 写端点凭据文件 $token_file（$PRIMARY_USER:$PRIMARY_USER 0600；token 值不打印）"
}

# 写 boxes 的租户授权 drop-in：IRIS_BOXES__TENANTS。
#
# 租户 id 用主用户名，允许主用户与系统服务 iris-infer 访问。boxes 按连接方的
# uid（SO_PEERCRED）判定能不能用某个租户：没在配置里列出的租户只允许守护进程
# 自身的 uid；iris-infer 是系统服务、与主用户不同 UID，所以两个 uid 都要写进去。
# uid 每次从系统解析，不写死数字。
#
# 要在 systemctl --user enable --now 之前落盘：用户管理器在 daemon-reload 后读它，
# 否则 iris-boxes.service 读不到 IRIS_BOXES__TENANTS。
write_boxes_tenant_dropin() {
    if [ -n "$CONFIG_FILE" ]; then
        rm -f "$BOXES_DROPIN_DIR/10-tenants.conf"
        log "boxes 租户授权已由 $CONFIG_FILE 渲染（10-config.conf）"
        return
    fi
    local tenant="$PRIMARY_USER"
    local primary_uid infer_uid
    primary_uid=$(id -u "$PRIMARY_USER") || die "取 $PRIMARY_USER 的 uid 失败"
    infer_uid=$(id -u "$IRIS_INFER_USER") || die "取 $IRIS_INFER_USER 的 uid 失败"

    install -d -m 0755 "$BOXES_DROPIN_DIR" || die "创建 $BOXES_DROPIN_DIR 失败"
    local dropin="$BOXES_DROPIN_DIR/10-tenants.conf"
    cat > "$dropin" <<EOF || die "写 $dropin 失败"
# 由 provision.sh 生成：boxes 的租户授权（IRIS_BOXES__TENANTS）。
# 租户 $tenant 允许 $PRIMARY_USER（${primary_uid}）与 $IRIS_INFER_USER（${infer_uid}）访问。
[Service]
Environment='IRIS_BOXES__TENANTS={"$tenant":{"uids":[${primary_uid},${infer_uid}]}}'
EOF
    chmod 0644 "$dropin"
    log "已写 $dropin：租户 $tenant 授权给 $PRIMARY_USER（${primary_uid}）与 $IRIS_INFER_USER（${infer_uid}）"
}

enable_linger_and_user_services() {
    if ! loginctl enable-linger "$PRIMARY_USER"; then
        die "loginctl enable-linger $PRIMARY_USER 失败"
    fi
    log "已为 $PRIMARY_USER 开启 linger"

    PRIMARY_UID=$(id -u "$PRIMARY_USER")
    # 主用户被加入 iris-services 之前，用户管理器（user@UID）可能已经启动（例：
    # 管理员先用主用户登录并 sudo 跑 provision；或 linger 早于 usermod 生效）。
    # 进程的附加组在 exec 时就固定了，不重起就拿不到 iris-services，
    # 用户服务绑 /run/iris/sockets 会 Permission denied。
    # 重起 user@UID 只影响该用户的 systemd --user 与其管理的服务（不影响 ssh 等
    # 登录会话），新进程按当前 NSS 组重读。
    if ! systemctl restart "user@${PRIMARY_UID}.service"; then
        die "重启 user@${PRIMARY_UID}.service 失败；请检查 systemctl status user@${PRIMARY_UID}.service"
    fi
    log "已重启 user@${PRIMARY_UID}.service（让它拿到 iris-services 组）"
    if ! systemctl is-active --quiet "user@${PRIMARY_UID}.service"; then
        die "user@${PRIMARY_UID}.service 重启后未 active；请检查 systemctl status user@${PRIMARY_UID}.service"
    fi
    # 重启只说明用户管理器活着；这里再确认 linger 真的落了盘（幂等：enable-linger
    # 重复调用无副作用，show-user 只读）。
    local linger
    linger=$(loginctl show-user "$PRIMARY_USER" -p Linger 2>/dev/null || true)
    if [ "$linger" != "Linger=yes" ]; then
        die "$PRIMARY_USER 的 linger 未生效：loginctl show-user $PRIMARY_USER -p Linger 输出 '${linger:-空}'"
    fi
    if [ ! -d "/run/user/${PRIMARY_UID}" ]; then
        die "/run/user/${PRIMARY_UID} 不存在；无法运行 systemctl --user"
    fi

    # 先 daemon-reload 再 enable --now：让用户管理器读到上面写的
    # /etc/systemd/user/iris-boxes.service.d/10-tenants.conf（IRIS_BOXES__TENANTS）。
    if ! run_as_primary systemctl --user daemon-reload; then
        die "systemctl --user daemon-reload 失败（用户 $PRIMARY_USER）"
    fi

    if ! run_as_primary systemctl --user enable --now "$PODMAN_SOCKET"; then
        die "启用用户级 $PODMAN_SOCKET 失败；请确认 podman 已安装且 $PRIMARY_USER 可运行 rootless podman"
    fi
    if ! run_as_primary systemctl --user is-active --quiet "$PODMAN_SOCKET"; then
        warn "$PODMAN_SOCKET 已 enable 但不是 active"
        FAILURES=$((FAILURES + 1))
    else
        log "已为 $PRIMARY_USER 启用并启动 $PODMAN_SOCKET"
    fi

    local unit
    for unit in "${USER_UNITS[@]}"; do
        if ! run_as_primary systemctl --user enable --now "$unit"; then
            warn "启用/启动 $unit 失败；用 systemctl --user status $unit 查看"
            FAILURES=$((FAILURES + 1))
        elif [ -n "$CONFIG_FILE" ] && ! run_as_primary systemctl --user try-restart "$unit"; then
            warn "重载配置后重启 $unit 失败；用 systemctl --user status $unit 查看"
            FAILURES=$((FAILURES + 1))
        elif ! run_as_primary systemctl --user is-active --quiet "$unit"; then
            warn "$unit 已 enable 但当前不是 active（可能二进制尚未实现或配置不完整）；用 systemctl --user status $unit 查看"
            FAILURES=$((FAILURES + 1))
        else
            log "已启用并运行用户服务 $unit"
        fi
    done
}

write_credential() {
    local key="$1"
    local tmp="${CRED_PATH}.tmp.$$"
    rm -f "$tmp"
    if ! ( umask 077; printf '%s' "$key" | systemd-creds encrypt --name="$CRED_NAME" - "$tmp" ); then
        rm -f "$tmp"
        die "systemd-creds encrypt 失败；请检查 /var/lib/systemd 是否在持久介质、系统是否支持 TPM2/host key"
    fi
    chown root:root "$tmp"
    chmod 0600 "$tmp"
    mv -f "$tmp" "$CRED_PATH"
    chown root:root "$CRED_PATH"
    chmod 0600 "$CRED_PATH"
    log "已加密写入 $CRED_PATH（root:root 0600）"
}

inject_api_key() {
    local have_cred=0
    local key=""

    if [ -z "$API_KEY_FILE" ] && [ -n "${CONFIG_API_KEY:-}" ]; then
        key="$CONFIG_API_KEY"
        CONFIG_API_KEY=""
        write_credential "$key"
        unset key
        have_cred=1
    elif [ -n "$API_KEY_FILE" ]; then
        key=$(tr -d '\r\n' < "$API_KEY_FILE")
        if [ -z "$key" ]; then
            die "API key 文件为空：$API_KEY_FILE"
        fi
        write_credential "$key"
        unset key
        have_cred=1
    elif [ -f "$CRED_PATH" ]; then
        chown root:root "$CRED_PATH"
        chmod 0600 "$CRED_PATH"
        log "已存在凭证 $CRED_PATH；保留现有密钥（轮换请传 --api-key-file）"
        have_cred=1
    else
        if [ -t 0 ]; then
            IFS= read -rsp "请输入 provider API key（不回显）: " key
            printf '\n' >&2
        elif ( : < /dev/tty ) 2>/dev/null; then
            IFS= read -rsp "请输入 provider API key（不回显）: " key < /dev/tty
            printf '\n' >&2
        else
            warn "缺少 $CRED_PATH，且没有可交互终端或 --api-key-file；未注入密钥"
            warn "请手动执行（注意不要留下 shell 历史）："
            warn "  systemd-creds encrypt --name=$CRED_NAME - $CRED_PATH"
            warn "  chmod 0600 $CRED_PATH && systemctl restart $INFER_UNIT"
            FAILURES=$((FAILURES + 1))
            return
        fi
        if [ -z "$key" ]; then
            die "未输入 API key；未写入凭证"
        fi
        write_credential "$key"
        unset key
        have_cred=1
    fi

    if [ "$have_cred" -eq 1 ]; then
        if ! systemctl restart "$INFER_UNIT"; then
            warn "重启 $INFER_UNIT 失败；用 journalctl -u $INFER_UNIT -b 查看"
            FAILURES=$((FAILURES + 1))
        elif ! systemctl is-active --quiet "$INFER_UNIT"; then
            warn "$INFER_UNIT 已启动但不是 active（可能二进制为空桩、缺少模型配置或密钥读取未实现）；用 journalctl -u $INFER_UNIT -b 查看"
            FAILURES=$((FAILURES + 1))
        else
            log "已重启并运行 $INFER_UNIT"
        fi
    fi
}

print_verification() {
    cat <<EOF
[irisos-provision] 验收命令（在 irisOS 主机上执行）：
  bootc status
  getent passwd $PRIMARY_USER $BREAKGLASS_USER root
  grep -x $IRISH_BIN /etc/shells
  loginctl show-user $PRIMARY_USER -p Linger
  systemctl status $INFER_UNIT --no-pager
  journalctl -u $INFER_UNIT -b --no-pager
  ls -lZ /var/lib/iris/credstore/iris-infer-api-key
  ls -l /etc/systemd/system/iris-infer.service.d /etc/systemd/user/iris-boxes.service.d
  ls -lZ /run/iris/sockets
  systemctl cat $INFER_UNIT --no-pager
  python3 -c 'import socket; s = socket.socket(socket.AF_UNIX); s.connect("/run/iris/sockets/infer.sock"); s.sendall(b"GET /.well-known/agent-card.json HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"); print(s.makefile("rb").read().decode(errors="replace"))'
  runuser -u $PRIMARY_USER -- $IRISH_BIN -p '你好'
  runuser -u $PRIMARY_USER -- env XDG_RUNTIME_DIR=/run/user/$PRIMARY_UID systemctl --user status $PODMAN_SOCKET ${USER_UNITS[*]} --no-pager
  runuser -u $PRIMARY_USER -- env XDG_RUNTIME_DIR=/run/user/$PRIMARY_UID systemctl --user cat ${USER_UNITS[*]} --no-pager
  runuser -u $PRIMARY_USER -- env XDG_RUNTIME_DIR=/run/user/$PRIMARY_UID journalctl --user -u iris-khala.service -b --no-pager
  ssh $PRIMARY_USER@<主机> true
  ssh $PRIMARY_USER@<主机> 'printf ok'
  ssh -t $PRIMARY_USER@<主机>
  scp <本地文件> $PRIMARY_USER@<主机>:~/
  sftp $PRIMARY_USER@<主机>
EOF
}

main() {
    log "开始 provisioning（主用户=$PRIMARY_USER，break-glass=$BREAKGLASS_USER）"
    prepare_config
    ensure_shells_entry
    ensure_primary_user
    ensure_primary_agents_dir
    ensure_sysusers_and_dirs
    ensure_khala_node_socket_dir
    ensure_breakglass_user
    ensure_root_shell

    if [ -n "$SSH_KEY_FILE" ]; then
        install_ssh_key_for "$PRIMARY_USER"
        install_ssh_key_for "$BREAKGLASS_USER"
    else
        log "未指定 --ssh-key-file；登录前请用 passwd 设置密码，或再次运行 --ssh-key-file <公钥文件>"
    fi

    # 顺序：先删旧版 A2A 文件，再落盘 uid 授权 drop-in（system 与 user 两套）
    # 并 reload，再启动用户服务（否则 boxes 读不到 IRIS_BOXES__TENANTS），
    # 最后注入 API key 重启 infer（此时 drop-in 已 daemon-reload）。
    cleanup_legacy_a2a_files
    write_infer_dropins
    ensure_khala_write_token
    write_boxes_tenant_dropin
    enable_linger_and_user_services
    inject_api_key
    print_verification

    if [ "$FAILURES" -gt 0 ]; then
        printf '[irisos-provision] 完成，但有 %s 项失败/未就绪；修复后重跑本脚本。\n' "$FAILURES" >&2
        exit 1
    fi
    log "provisioning 完成"
}

main "$@"
