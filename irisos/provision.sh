#!/usr/bin/env bash
# irisOS 首次启动 provisioning。
#
# 在已启动的 irisOS 上以 root 运行；幂等，可反复执行：
#   sudo /usr/libexec/irisos/provision.sh [选项]
#
# 本脚本做的事：
#   1. 应用 sysusers，确认 iris-infer 系统用户与 /var/lib/iris/credstore；
#   2. 创建/修正主用户 iris（登录 shell /usr/bin/irish）与 break-glass 管理员
#      iris-admin（shell /bin/bash，wheel 组）；root 保持 /bin/bash 不改；
#   3. 确认 /etc/shells 含 /usr/bin/irish；
#   4. 生成 A2A 客户端 token（首次）：写 /etc/iris/a2a-token、infer 的加密
#      凭证 iris-infer-client-iris、/etc/iris/a2a.env 与 /etc/profile.d 钩子；
#      并把 irisOS 集成配置 /etc/iris/irisos.toml（缺失时从镜像默认副本生成）
#      分发到各模块自己的配置文件 /etc/iris/{infer,khala,irish,skill,boxes}.toml；
#   5. 开启 iris 的 linger，并启用用户级 podman.socket、iris-skill、
#      iris-khala、iris-boxes；
#   6. 把 provider API key 用 systemd-creds 加密写入
#      /var/lib/iris/credstore/iris-infer-api-key（root:root 0600）并重启
#      iris-infer.service；
#   7. 可选安装 SSH 公钥（--ssh-key-file），最后打印验收命令。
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
A2A_TOKEN_FILE="/etc/iris/a2a-token"
A2A_ENV_FILE="/etc/iris/a2a.env"
A2A_PROFILE="/etc/profile.d/iris-a2a.sh"
# irisOS 自己的集成配置；由它分发各模块的配置文件。
IRISOS_TOML="/etc/iris/irisos.toml"
# 镜像自带的初始副本（/usr 随镜像只读更新）。
IRISOS_TOML_TEMPLATE="/usr/share/iris/irisos.toml"
CLIENT_CRED_NAME="iris-infer-client-iris"
CLIENT_CRED_PATH="${CRED_DIR}/${CLIENT_CRED_NAME}"
INFER_UNIT="iris-infer.service"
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

选项：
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
SSH_KEY_FILE=""

while [ "$#" -gt 0 ]; do
    case "$1" in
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

for cmd in useradd usermod loginctl runuser systemctl systemd-creds getent install id grep env awk; do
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
    install -d -m 0775 -o root -g iris-services /run/iris/sockets
    log "跨服务 socket 目录 /run/iris/sockets 已就绪（组 iris-services）"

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

check_root_shell() {
    local shell
    shell=$(getent passwd root | cut -d: -f7)
    if [ "$shell" = "/bin/bash" ]; then
        log "root 登录 shell 为 /bin/bash（保持不变）"
    else
        warn "root 登录 shell 当前为 ${shell:-空}，不是 /bin/bash；本脚本不会修改 root"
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

enable_linger_and_user_services() {
    if ! loginctl enable-linger "$PRIMARY_USER"; then
        die "loginctl enable-linger $PRIMARY_USER 失败"
    fi
    log "已为 $PRIMARY_USER 开启 linger"

    PRIMARY_UID=$(id -u "$PRIMARY_USER")
    if ! systemctl is-active --quiet "user@${PRIMARY_UID}.service"; then
        if ! systemctl start "user@${PRIMARY_UID}.service"; then
            die "启动 user@${PRIMARY_UID}.service 失败；请检查 systemctl status user@${PRIMARY_UID}.service"
        fi
    fi
    if ! systemctl is-active --quiet "user@${PRIMARY_UID}.service"; then
        die "用户管理器 user@${PRIMARY_UID}.service 未处于 active"
    fi
    if [ ! -d "/run/user/${PRIMARY_UID}" ]; then
        die "/run/user/${PRIMARY_UID} 不存在；无法运行 systemctl --user"
    fi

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
        elif ! run_as_primary systemctl --user is-active --quiet "$unit"; then
            warn "$unit 已 enable 但当前不是 active（可能二进制尚未实现或配置不完整）；用 systemctl --user status $unit 查看"
            FAILURES=$((FAILURES + 1))
        else
            log "已启用并运行用户服务 $unit"
        fi
    done
}

# 生成一个 64 位十六进制的随机 token。
make_token() {
    od -An -tx1 -N32 /dev/urandom | tr -d ' \n'
}

# 确保 /etc/iris/irisos.toml 存在：缺失时从镜像默认副本生成一份（不含密钥）。
ensure_irisos_toml() {
    if [ -f "$IRISOS_TOML" ]; then
        log "复用已有 $IRISOS_TOML"
        return
    fi
    [ -f "$IRISOS_TOML_TEMPLATE" ] || die "$IRISOS_TOML 不存在，且镜像默认副本 $IRISOS_TOML_TEMPLATE 也缺；请从镜像重新安装"
    install -m 0644 -o root -g root "$IRISOS_TOML_TEMPLATE" "$IRISOS_TOML"
    log "已用镜像默认值生成 $IRISOS_TOML（改集成配置请编辑它，再重跑本脚本）"
}

# 把 /etc/iris/irisos.toml 按顶层表名分发到各模块的配置文件。
#
# 映射：[provider]/[providers.*]/[infer]/[storage]/[mcp] -> infer.toml；
# [agent]/[daemon]/[khala] -> khala.toml；[a2a] -> irish.toml；
# [skill] -> skill.toml；[boxes] -> boxes.toml。skill.toml 与 boxes.toml 是
# 平铺格式，所以那里要写 [skill]/[boxes] 段，并在输出时去掉表头里的模块名
# （[boxes.limits] -> [limits]）。每次重跑都重新生成，改集成配置请改 irisos.toml。
distribute_config() {
    install -d -m 0755 -o root -g root /etc/iris
    awk -v dir=/etc/iris -v src="$IRISOS_TOML" '
        BEGIN {
            n = split("infer khala irish skill boxes", mods)
            for (i = 1; i <= n; i++) {
                out[mods[i]] = dir "/" mods[i] ".toml"
                print "# 由 irisos provision.sh 从 " src " 生成，勿直接编辑；改集成配置请改 " src > out[mods[i]]
            }
            cur = ""
            nbuf = 0
        }
        function route(name) {
            if (name == "provider" || name == "providers" || name == "infer" || name == "storage" || name == "mcp") return "infer"
            if (name == "agent" || name == "daemon" || name == "khala") return "khala"
            if (name == "a2a") return "irish"
            if (name == "skill" || name == "boxes") return name
            return ""
        }
        function flush(target,   i) {
            for (i = 1; i <= nbuf; i++) print buf[i] > out[target]
            nbuf = 0
        }
        END {
            if (cur != "") flush(cur)
        }
        {
            line = $0
            # 注释先挂起：紧贴下一个 [段] 表头的归新段，其余留在当前段。
            if (line ~ /^[ \t]*#/) {
                buf[++nbuf] = line
                next
            }
            if (line ~ /^[ \t]*$/) {
                if (cur != "") flush(cur)
                else nbuf = 0
                if (cur != "") print line > out[cur]
                next
            }
            if (line ~ /^[ \t]*\[/) {
                header = line
                sub(/^[ \t]*\[+[ \t]*/, "", header)
                sub(/[ \t]*\].*$/, "", header)
                name = header
                sub(/\..*$/, "", name)
                target = route(name)
                if (target == "") {
                    print "[irisos-provision] 警告：irisos.toml 里的 [" name "] 不属于任何模块，已忽略" > "/dev/stderr"
                    cur = ""
                    nbuf = 0
                    next
                }
                if (cur == "") nbuf = 0      # 文件头部的注释不归任何模块
                else flush(target)          # 紧贴表头的注释跟着新段走
                if (target == "skill" || target == "boxes") {
                    # 平铺格式：去掉表头里的模块名（[skill] 本身不输出）。
                    rest = substr(header, length(name) + 1)
                    if (rest != "") {
                        rest = substr(rest, 2)
                        if (line ~ /^[ \t]*\[\[/) print "[[" rest "]]" > out[target]
                        else print "[" rest "]" > out[target]
                    }
                } else {
                    print line > out[target]
                }
                cur = target
                next
            }
            if (cur == "") {
                print "[irisos-provision] 警告：irisos.toml 顶层的键不在任何 [段] 里，已忽略：" line > "/dev/stderr"
                nbuf = 0
                next
            }
            flush(cur)
            print line > out[cur]
        }
    ' "$IRISOS_TOML" || die "分发 $IRISOS_TOML 失败；请检查它的 TOML 语法"
    chown root:root /etc/iris/infer.toml /etc/iris/khala.toml /etc/iris/irish.toml /etc/iris/skill.toml /etc/iris/boxes.toml
    chmod 0644 /etc/iris/infer.toml /etc/iris/khala.toml /etc/iris/irish.toml /etc/iris/skill.toml /etc/iris/boxes.toml
    log "已从 $IRISOS_TOML 分发 /etc/iris/{infer,khala,irish,skill,boxes}.toml"
    authorize_boxes_tenant
}

# boxes 的租户授权：租户 id 用主用户名，允许主用户与系统服务 iris-infer 访问。
#
# boxes 按连接方的 uid（SO_PEERCRED）判定能不能用某个租户：没在配置里列出的
# 租户只允许守护进程自身的 uid。iris-infer 是系统服务、与主用户不同 UID，所以
# 要把两个 uid 都写进 boxes.toml；uid 每次从系统解析，不写死数字。
authorize_boxes_tenant() {
    local tenant="$PRIMARY_USER"
    local primary_uid infer_uid
    primary_uid=$(id -u "$PRIMARY_USER") || die "取 $PRIMARY_USER 的 uid 失败"
    infer_uid=$(id -u "$IRIS_INFER_USER") || die "取 $IRIS_INFER_USER 的 uid 失败"
    cat >> /etc/iris/boxes.toml <<EOF

[tenants.$tenant]
uids = [$primary_uid, $infer_uid]
EOF
    chown root:root /etc/iris/boxes.toml
    chmod 0644 /etc/iris/boxes.toml
    log "boxes 租户 $tenant 授权给 $PRIMARY_USER（$primary_uid）与 $IRIS_INFER_USER（$infer_uid）"
}

# A2A 接线与配置分发：客户端 token（irish / khala ↔ infer）、各模块配置。
#
# - /etc/iris/a2a-token（root:<主用户> 0640）：服务端与客户端的共同真源；
# - 加密副本 /var/lib/iris/credstore/iris-infer-client-iris：infer 的
#   [[infer.clients]] 用 token_file 从 $CREDENTIALS_DIRECTORY 读；
# - /etc/iris/a2a.env（root:<主用户> 0640）：用户服务的 EnvironmentFile 与
#   /etc/profile.d 钩子读它，供 irish（IRIS_A2A_*）与 khala（IRIS_KHALA_A2A_TOKEN）；
# - /etc/iris/{infer,khala,irish,skill,boxes}.toml：由 ensure_irisos_toml 与
#   distribute_config 从 /etc/iris/irisos.toml 生成（各模块读自己的文件）。
#
# 要在启动用户服务之前跑：skill 与 boxes 的单元带 --config 指向 /etc/iris/ 下的
# 文件，文件不存在时它们会尝试生成默认配置并因写不了 /etc 而启动失败。
setup_a2a() {
    install -d -m 0755 -o root -g root /etc/iris
    install -d -m 0755 -o root -g root /etc/profile.d

    ensure_irisos_toml
    distribute_config

    local token=""
    if [ -f "$A2A_TOKEN_FILE" ]; then
        token=$(tr -d '\r\n' < "$A2A_TOKEN_FILE")
    fi
    if [ -z "$token" ]; then
        token=$(make_token)
        [ -n "$token" ] || die "生成 A2A 客户端 token 失败"
        ( umask 027; printf '%s\n' "$token" > "$A2A_TOKEN_FILE" )
        log "已生成 A2A 客户端 token：$A2A_TOKEN_FILE"
    else
        log "复用已有 A2A 客户端 token：$A2A_TOKEN_FILE"
    fi
    chown root:"$PRIMARY_USER" "$A2A_TOKEN_FILE"
    chmod 0640 "$A2A_TOKEN_FILE"

    local tmp="${CLIENT_CRED_PATH}.tmp.$$"
    rm -f "$tmp"
    if ! ( umask 077; printf '%s' "$token" | systemd-creds encrypt --name="$CLIENT_CRED_NAME" - "$tmp" ); then
        rm -f "$tmp"
        die "加密 A2A 客户端 token 失败；systemd-creds 需要持久 /var/lib/systemd 或 TPM2"
    fi
    chown root:root "$tmp"
    chmod 0600 "$tmp"
    mv -f "$tmp" "$CLIENT_CRED_PATH"
    chown root:root "$CLIENT_CRED_PATH"
    chmod 0600 "$CLIENT_CRED_PATH"
    log "已写入 infer 的客户端 token 凭证：$CLIENT_CRED_PATH"

    ( umask 027
      cat > "$A2A_ENV_FILE" <<EOF
# 由 irisos provision.sh 生成：irish / khala 调 infer 的 bearer token。
IRIS_A2A_SANDBOX_TOKEN=$token
IRIS_A2A_LOCAL_TOKEN=$token
IRIS_KHALA_A2A_TOKEN=$token
EOF
    )
    chown root:"$PRIMARY_USER" "$A2A_ENV_FILE"
    chmod 0640 "$A2A_ENV_FILE"

    cat > "$A2A_PROFILE" <<'EOF'
# irish 从环境变量读 infer 客户端的 bearer token（见 docs/research/irish.md）。
if [ -r /etc/iris/a2a.env ]; then
    set -a
    . /etc/iris/a2a.env
    set +a
fi
EOF
    chmod 0644 "$A2A_PROFILE"
    unset token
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

    if [ -n "$API_KEY_FILE" ]; then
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
  ls -l /var/lib/iris/credstore/iris-infer-client-iris /etc/iris/a2a-token /etc/iris/a2a.env
  ls -l /etc/iris/*.toml
  curl -s http://127.0.0.1:8787/healthz
  curl -s http://127.0.0.1:8787/.well-known/agent-card.json
  curl -s -H "Authorization: Bearer \$(cat /etc/iris/a2a-token)" \\
       -H 'Content-Type: application/json' -H 'A2A-Version: 1.0' \\
       -d '{"jsonrpc":"2.0","id":1,"method":"GetAgentCard","params":{}}' \\
       http://127.0.0.1:8787/agents/sandbox/jsonrpc
  runuser -u $PRIMARY_USER -- env XDG_RUNTIME_DIR=/run/user/$PRIMARY_UID systemctl --user status $PODMAN_SOCKET ${USER_UNITS[*]} --no-pager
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
    ensure_shells_entry
    ensure_sysusers_and_dirs
    ensure_primary_user
    ensure_breakglass_user
    check_root_shell

    if [ -n "$SSH_KEY_FILE" ]; then
        install_ssh_key_for "$PRIMARY_USER"
        install_ssh_key_for "$BREAKGLASS_USER"
    else
        log "未指定 --ssh-key-file；登录前请用 passwd 设置密码，或再次运行 --ssh-key-file <公钥文件>"
    fi

    # 先写配置与 a2a.env，再启动用户服务；否则它们读不到 /etc/iris/*.toml。
    setup_a2a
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
