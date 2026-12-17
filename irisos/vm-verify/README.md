# irisOS 本机端到端验证机（纯 qemu）

这套脚本在宿主机上用**纯 `qemu-system-x86_64`** 起一台临时 Fedora Cloud 45 验证机，
cloud-init 拉取本仓库的 staging 包跑 `provision.sh`，然后逐项断言并输出报告。
用来验证：

- `provision.sh` 端到端可重跑（返回 0）；系统用户/组、`/run/iris/sockets` 权限与套接字属组；
- `/etc/irisos/irisos.toml` 为 0600 且不含 `api_key`；
- 系统服务 `iris-infer`、用户级 `podman.socket` 与 `iris-skill`/`iris-khala`/`iris-boxes` 均 active；
- UDS 入口：`/healthz`、根 agent-card、A2A `SendMessage`；
- 对外 HTTP 入口：401 鉴权、`/cards` 增删改查（200/201/204/400/409）、卡片更新同步到
  A2A agent-card、重启后卡片持久化；
- `irish -c`（普通命令）与 `irish -p`（AI 提问）；`sshd` active。

它**不验证** bootc 镜像本身的启动/升级/回滚（验证机是 Fedora Cloud 45 + cloud-init，
不是 bootc 镜像），也不能替代真实环境下的 rootless Podman 沙箱与 SELinux 测试。

## 不依赖 libvirt，不碰你已有的虚拟机

- 全程只用 `qemu-system-x86_64` + `qemu-img` + `genisoimage`/`mkisofs`，不调用任何
  libvirt/virsh 命令。
- **不要用 libvirt session 域**（`qemu:///session`）：它会和用户已有的虚拟机共用同一个
  `virtqemud`，空闲超时会停掉该会话下的所有域（包括正在使用的 Windows 虚拟机）。
- 监听端口都能用环境变量改，默认只绑 `127.0.0.1` 做转发。

## 前置条件

- 宿主有 `/dev/kvm`，可用的 `qemu-system-x86_64`、`qemu-img`、`genisoimage`（或
  `mkisofs`）、`ssh-keygen`、`python3`、`patchelf`（在 nix devShell 里），以及
  `podman`（验证机的 boxes 沙箱需要 rootless Podman，Fedora Cloud 45 镜像自带）；
- 一份 Fedora Cloud 45 base qcow2，默认读
  `$HOME/.local/share/libvirt/images/irisos-cloud-45.qcow2`（路径可用 `VM_BASE_IMAGE` 改；
  只是文件路径，**不会启动 libvirt**）；
- 仓库根有本地 `irisos.toml`（gitignore），或用已经渲染好的 `irisos/dist/vm-config.toml`。
  想验对外 HTTP 与卡片项，配置里要开启 `[infer.http]`（例如
  `listen = "0.0.0.0:8080"` 或 `"127.0.0.1:8080"`，
  `token_file = "/var/lib/iris-infer/iris-infer-http-token"`）；`launch.sh` 会调
  `render-config.py --strip-secrets` 生成无密钥副本，真实 key 不进 VM 配置；
- 一个真实 provider API key 文件，路径用环境变量 `VM_API_KEY_FILE` 传（默认
  `irisos/dist/vm-api-key.txt`），**不要入库**、不要写进脚本；用占位 key 也能跑，
  模型调用失败会被标成 `INFO` 而不是 `FAIL`；
- 宿主还要在 nix devShell 里构建（容器里没有 cc）：`nix develop` 后执行下列命令。

## 完整步骤

均以仓库根为当前目录。

### 1. 构建并打包 staging

```sh
bash irisos/vm-verify/stage.sh
```

做四件事：`cargo build --release --locked`；把五个二进制复制到 `irisos/dist/`；用
`patchelf --set-interpreter`（按 `uname -m` 选 x86_64/aarch64）与
`--set-rpath /lib64:/usr/lib64` 处理 nix 产物；打包
`irisos/dist/iris-staging.tar.gz`（含 `usr/bin/{irish,khala,infer,skill,boxes}`、
`usr/libexec/irisos/{provision.sh,render-config.py}`、systemd 系统/用户单元、
`sysusers.d` 与 `tmpfiles.d`），并把 `run.sh` 复制到 `irisos/dist/` 供 serve。

### 2. 启动 HTTP 文件服务

```sh
python3 irisos/vm-verify/serve.py --port 8001 --report irisos/dist/report.log
```

`GET` 提供 `irisos/dist` 下的文件，`POST /report` 追加到报告日志（带
`=== END REPORT ===` 分隔）。默认端口 8001（可用 `--port` 或 `VM_SERVE_PORT` 改）。
该服务默认监听 `0.0.0.0` 让 qemu user 网络的 `10.0.2.2` 可达，而 `irisos/dist` 下有
VM 用的 API key 副本；请只在可信本地网络运行，或者加防火墙规则。

### 3. 启动验证机

```sh
bash irisos/vm-verify/launch.sh
```

它会在被忽略的 `irisos/dist/vm-verify/` 下生成运行期文件（叠加盘、cloud-init seed、
SSH 密钥对、`http-token.txt`），然后用纯 `qemu-system-x86_64 -daemonize` 启动：

- 叠加盘 `overlay.qcow2`（每次重建，基础镜像只读）；
- cloud-init NoCloud seed：`-volid cidata -joliet -rock`，`instance-id` 按时间戳
  重新生成，保证每次重建都触发 cloud-init；
- `-netdev user,hostfwd=tcp:127.0.0.1:2224-:22,hostfwd=tcp:127.0.0.1:18081-:8080`；
- `-smbios type=1,serial=ds=nocloud`、`-display none`、`-serial file:...`、
  `-monitor none`、`-daemonize -pidfile ...`。

常用环境变量：

| 变量 | 默认值 | 说明 |
| --- | --- | --- |
| `VM_BASE_IMAGE` | `$HOME/.local/share/libvirt/images/irisos-cloud-45.qcow2` | Fedora Cloud 45 base qcow2 |
| `VM_SSH_PORT` | `2224` | 宿主本机转到 guest 22 的端口 |
| `VM_HTTP_PORT` | `18081` | 宿主本机转到 guest 8080 的端口 |
| `VM_SERVE_PORT` | `8001` | `serve.py` 端口，写入 user-data 与 run.sh 环境 |
| `VM_MEM` / `VM_CPUS` | `4096` / `2` | 给 guest 的内存 MB 与 vCPU |
| `VM_CONFIG` | `<repo>/irisos.toml` | 要用 `render-config.py` 渲染的配置 |
| `VM_API_KEY_FILE` | `<dist>/vm-api-key.txt` | provider API key 文件路径（不入库） |
| `VM_RUNTIME_DIR` | `<dist>/vm-verify` | 运行期产物目录（已被 gitignore） |
| `VM_INSTANCE_ID` | 时间戳 | cloud-init instance-id 后缀 |
| `GENISOIMAGE` | 自动探测 | 指定 `genisoimage` 或 `mkisofs` |

若改了 `VM_SERVE_PORT`，记得用同一个值启动 `serve.py`。验证机启动后大约几分钟内，
cloud-init 会下载 `run.sh` 执行并把整段输出 POST 回宿主；root 初始密码见
`vm/user-data`（`irisos`）。

### 4. 看报告

```sh
tail -f irisos/dist/report.log
```

报告里逐条是 `PASS:` / `FAIL:` / `INFO:` 行，最后有
`=== SUMMARY: PASS=.. FAIL=.. INFO=.. ===` 与 `=== ALL DONE ===`。
`INFO` 包含模型调用失败（测试占位 key 或上游不可达）等不算失败的情况。
串口日志在 `irisos/dist/serial.log`，serve 日志在 `irisos/dist/serve.log`。

### 5. 收尾（杀 qemu）

```sh
kill "$(cat irisos/dist/vm-verify/qemu.pid)"
# 确认进程退出后可删除运行期产物（可选）：
# rm -rf irisos/dist/vm-verify/overlay.qcow2 irisos/dist/vm-verify/seed.iso
```

不需要也不应该用 libvirt/virsh 清理；`launch.sh` 会把 pid 写进
`irisos/dist/vm-verify/qemu.pid`（也可用 `VM_PIDFILE` 改）。

## run.sh 做了什么

验证机里的 `run.sh`（由 cloud-init 下载并执行）依次：

1. 解包 staging 到 `/`，建 systemd 用户（`systemd-sysusers`），enable
   `iris-infer.service`；
2. 从宿主 `serve.py` 拉取 SSH 公钥、无密钥配置、provider key 与对外 HTTP token；
   把 token 安装为 `/var/lib/iris-infer/iris-infer-http-token`（0600，属主
   `iris-infer`）；
3. 运行 `provision.sh --ssh-key-file --config-file --api-key-file`，打印并断言
   `PROVISION_RC=0`；
4. 断言配置权限与无 `api_key`、`/run/iris/sockets` 为 3775/`iris-services`、
   四个套接字属组与 0660；
5. 断言 `iris-infer`、`podman.socket`、`iris-skill`/`iris-khala`/`iris-boxes`
   状态；
6. 断言 UDS 的 `/healthz`、根卡片、A2A；对外 HTTP 的 401、鉴权、`/cards` 增删改查、
   卡片更新同步到 A2A agent-card、重启持久化；
7. 断言 `irish -c` 与 `irish -p`、`sshd` active；
8. 最后输出 `=== ALL DONE ===`。

任何一条命令失败都不会中断整个脚本（显式 `PASS`/`FAIL` 行，命令后带 `|| true`）。

## 已知限制

- 不验证 bootc 镜像本身（启动、`bootc install/upgrade/rollback`、SELinux 标签、
  `bootc container lint` 之外的行为）。
- 不验证 `scp`/`sftp`、SSH 交互 shell、真实 rootless Podman 沙箱与 TPM2 凭证轮换。
- 验证机跑完即弃（叠加盘），不会回写基础镜像；不碰宿主已有的 libvirt 域。
