# irisOS bootc 真机镜像验证（bootc-image-builder + 纯 qemu）

这套脚本把本地宿主机 rootful podman 里已经构建好的 bootc 镜像（默认 `localhost/irisos:dev`）用
`quay.io/centos-bootc/bootc-image-builder:latest` 转成 qcow2（当前网络下 `quay.io/osbuild/bootc-image-builder` 返回 unauthorized，centos-bootc 的构建器对任意 bootc 镜像通用），再用宿主的
`/usr/bin/qemu-system-x86_64` 直接启动，最后在宿主机侧驱动完成首次启动的
`provision.sh` 与端到端断言。

与 `irisos/vm-verify/` 的分工：

- `irisos/vm-verify/`：Fedora Cloud 45 + cloud-init，验的是「把 staging 包装进通用系统」；
- `irisos/bootc-verify/`（本目录）：验的是**真实 bootc 镜像产物**——镜像构建期
  烘进去的二进制/单元/`provision.sh`/无密钥 `irisos.toml`，首次启动后手动
  `provision.sh` 的完整效果。

它验什么：`provision.sh` 可执行且返回 0；`/etc/irisos/irisos.toml` 为 0600 且不含
`api_key`；`/run/iris/sockets` 为 3775/`iris-services`；`iris-infer` 与
`podman.socket`/`iris-skill`/`iris-khala`/`iris-boxes` 四个用户单元 active；
`/usr/share/iris/boxes/sandbox-image.tar` 可被 rootless podman 导入；boxes 租户自动
注入；UDS 与对外 HTTP 的 A2A；对外 HTTP 的 401 与 `/cards` 增删改查（含重启持久）；
`irish -c`；宿主侧再用 `127.0.0.1:18082` 复验 `/healthz`、401 与卡片端点。

## 不依赖 libvirt，不碰你已有的虚拟机

- 全程只用 `qemu-system-x86_64`，不调用任何 libvirt 命令（**不要用 libvirt**：
  session 域会与用户已有的虚拟机共用 `virtqemud`，空闲超时会停掉它们）。
- 宿主机的 rootful podman 通过 `flatpak-spawn --host sudo -n podman "$@"` 调用（宿主
  与当前环境共享同一文件系统与路径，所以 `$WT`/`$DIST` 里的绝对路径在宿主上同样
  有效）；宿主的 qemu/pidfile 操作也走 `flatpak-spawn --host`。在宿主上直接跑这些脚本
  时（没有 `flatpak-spawn`）自动退回直接调用。
- 端口默认只绑 `127.0.0.1`；SSH 2225、对外 HTTP 映射 18082。

## 前置条件

- 宿主机 rootful podman 里已有源镜像（默认 `localhost/irisos:dev`）——由
  `bash .agents/skills/irisos-build/scripts/build.sh` 构建；
- 宿主机能 `sudo -n podman`（rootful）、能拉
  `quay.io/centos-bootc/bootc-image-builder:latest`；
- 宿主机有 `/usr/bin/qemu-system-x86_64` 与 `/dev/kvm`；
- 仓库根的 `irisos.toml` 已配好（镜像内 `/usr/libexec/irisos/irisos.toml` 是它的无密钥
  副本）。**想验对外 HTTP 与卡片项，`irisos.toml` 必须开启 `[infer.http]`**：
  `listen = "0.0.0.0:8080"` 与 `token_file = "/var/lib/iris-infer/iris-infer-http-token"`；
  改完配置要用 `build.sh` 重建镜像；
- 在仓库的 nix devShell 里运行（需要 `python3`、`ssh`/`scp`、`ssh-keygen`、`curl`）。

## 完整步骤

均以仓库根为当前目录。产物全部在 `irisos/dist/bootc-verify/`（`irisos/dist` 已被
`irisos/.gitignore` 忽略，**不入库**）。

### 1. 镜像 → qcow2

```sh
bash irisos/bootc-verify/to-qcow2.sh
```

它依次：

1. 在 `irisos/dist/bootc-verify/` 生成 SSH 密钥对（`ssh-key`/`ssh-key.pub`，ed25519）与
   注入用户的随机密码（`iris-password.txt`，0600）；
2. 生成 `config.toml`（bootc-image-builder 的 `--config` 配置：注入主用户 `iris`、SSH
   公钥、wheel 组即 sudo）与 `blueprint.toml`（同一份 customizations 的 blueprint 写法，
   仅对照/备用）；
3. 确认宿主 rootful podman 里有源镜像，拉 `bootc-image-builder`；
4. 以 `--privileged --security-opt label=type:unconfined_t` 运行容器，挂载
   `/var/lib/containers/storage:/var/lib/containers/storage`（`--local` 读本地镜像）、
   输出目录与 `config.toml`（宿主有 `/run/libpod` 时一并挂上），参数
   `--local --type qcow2 --rootfs xfs --config /config.toml <源镜像>`（该版本 BIB 没有 `-t` 简写；不传 `--rootfs` 时本机实测报 `missing required info: DefaultRootFs`）；
5. 把产出（`qcow2/disk.qcow2` 或 `disk.qcow2`，随 BIB 版本）改名为
   `bootc-verify.qcow2`；若属主是 root，尝试 `sudo -n chown` 交还给当前用户（失败会给出
   手动命令）。

### 2. 启动验证机

```sh
bash irisos/bootc-verify/launch-qemu.sh
```

直接用宿主的 `/usr/bin/qemu-system-x86_64` 启动（不经 libvirt）：

`-enable-kvm -cpu host -smp 2 -m 4096 -machine q35`、virtio 磁盘
（`-drive file=...,if=virtio,format=qcow2`）、`virtio-net-pci`、
`-netdev user,id=n0,hostfwd=tcp:127.0.0.1:2225-:22,hostfwd=tcp:127.0.0.1:18082-:8080`、
`-display none -serial file:.../serial.log -monitor none -daemonize -pidfile .../qemu.pid`。

启动前若自己的 pidfile（`bootc-verify/qemu.pid`）里的进程还活着，先停掉它（只读自己
的 pidfile，不碰其他进程），并清掉旧的 `serial.log`。

### 3. 验证

```sh
bash irisos/bootc-verify/verify.sh
```

宿主机侧驱动（不依赖 cloud-init）：等 SSH 就绪（默认 `iris@127.0.0.1:2225`，带
`StrictHostKeyChecking=no`、`UserKnownHostsFile=/dev/null`、`ConnectTimeout=5`；
`iris` 登不上时回退试 `iris-admin`/`root`，都不行就打印串口日志与排查提示）；把
`guest-check.sh`、`ssh-key.pub`、API key（或占位 key）、HTTP token 传到验证机
`/tmp`；用 `sudo -S`（密码来自 `iris-password.txt`）在验证机里跑 `guest-check.sh`；
注意这一步依赖 `to-qcow2.sh` 注入的 wheel 组与密码（`provision.sh` 只把 break-glass
用户加进 wheel，不给主用户设密码也不改它的组）；
再用宿主侧 `http://127.0.0.1:18082` 复验 `/healthz`、`/cards` 的 401 与带 token 的
200、`/agents/iris/.well-known/agent-card.json`。

结果写在 `irisos/dist/bootc-verify/report.log`，逐条是 `PASS:`/`FAIL:`/`INFO:`，最后
打印 `=== SUMMARY: ... ===` 与 `=== ALL DONE ===`；有 FAIL 时脚本退出码为 1。

### 4. 一次跑完（可选）

```sh
bash irisos/bootc-verify/all.sh
```

串起 `to-qcow2.sh` → `launch-qemu.sh` → `verify.sh`。已转换好 qcow2 时可用
`SKIP_TO_QCOW2=1` 跳过；验证机已在跑时用 `SKIP_LAUNCH=1`；只想启动不验证用
`SKIP_VERIFY=1`。

### 5. 收尾

```sh
# 在宿主上：
flatpak-spawn --host kill "$(cat irisos/dist/bootc-verify/qemu.pid)"
```

## 环境变量

### to-qcow2.sh

| 变量 | 默认值 | 说明 |
| --- | --- | --- |
| `IRISOS_REPO_ROOT` | 脚本目录的 `../..` | 仓库根 `WT` |
| `IRISOS_DIST` | `<WT>/irisos/dist` | 产物目录 `DIST` |
| `BOOTC_VERIFY_DIR` | `<DIST>/bootc-verify` | 本工具产物目录 |
| `BOOTC_SOURCE_IMAGE` | `localhost/irisos:dev` | 本地 rootful podman 里的源镜像（必须带 `localhost/` 前缀） |
| `BOOTC_BUILDER_IMAGE` | `quay.io/centos-bootc/bootc-image-builder:latest` | bootc-image-builder 镜像 |
| `BOOTC_ROOTFS` | `xfs` | qcow2 的根文件系统类型（不传时 BIB 报 DefaultRootFs） |
| `BOOTC_USER` | `iris` | 注入镜像的用户名（主用户） |
| `BOOTC_SSH_KEY` | `<OUT>/ssh-key` | 注入镜像的 SSH 私钥（公钥取 `.pub`） |
| `BOOTC_PASSWORD_FILE` | `<OUT>/iris-password.txt` | 注入用户密码的文件 |
| `FLATPAK_SPAWN` | `flatpak-spawn` | 没有它时退回直接调用 |

### launch-qemu.sh

| 变量 | 默认值 | 说明 |
| --- | --- | --- |
| `DISK` | `<OUT>/bootc-verify.qcow2` | 启动的磁盘 |
| `SSH_PORT` | `2225` | 宿主本机转到 guest 22 的端口 |
| `HTTP_PORT` | `18082` | 宿主本机转到 guest 8080 的端口 |
| `MEM` / `CPUS` | `4096` / `2` | guest 内存 MB 与 vCPU |
| `MAC` | `52:54:00:bc:0c:01` | guest 网卡 MAC |
| `SERIAL_LOG` | `<OUT>/serial.log` | 串口日志 |
| `PIDFILE` | `<OUT>/qemu.pid` | qemu pidfile |
| `QEMU` | `/usr/bin/qemu-system-x86_64` | 宿主的 qemu 可执行文件 |

### verify.sh

| 变量 | 默认值 | 说明 |
| --- | --- | --- |
| `DISK` / `SSH_KEY` | `<OUT>/bootc-verify.qcow2` / `<OUT>/ssh-key` | 磁盘与登录私钥 |
| `SSH_PORT` / `HTTP_PORT` | `2225` / `18082` | 与 `launch-qemu.sh` 一致 |
| `SSH_USER` | `iris` | 登录验证机的用户 |
| `PRIMARY_USER` | `iris` | 验证机内的主用户（与 `BOOTC_USER` 一致） |
| `REPORT` | `<OUT>/report.log` | 报告文件 |
| `BOOTC_API_KEY_FILE` | `<DIST>/vm-api-key.txt`（没有则占位 key） | provider API key 文件（不入库） |
| `BOOTC_CONFIG_FILE` | 空 | 给了就上传并给 `provision.sh` 传 `--config-file` |
| `BOOTC_SSH_TIMEOUT` | `300` | 等 SSH 就绪的秒数 |

## 产物路径（都在 `irisos/dist/bootc-verify/`）

| 文件 | 由谁生成 | 说明 |
| --- | --- | --- |
| `config.toml` | `to-qcow2.sh` | bootc-image-builder `--config`（含密码与公钥，0600） |
| `blueprint.toml` | `to-qcow2.sh` | 同一份 customizations 的 blueprint 写法（对照/备用） |
| `ssh-key` / `ssh-key.pub` | `to-qcow2.sh` | 注入镜像的 ed25519 密钥对 |
| `iris-password.txt` | `to-qcow2.sh` | 注入用户 `iris` 的随机密码（0600，`sudo` 用） |
| `bootc-verify.qcow2` | `to-qcow2.sh` | 转换出的 bootc 磁盘镜像 |
| `serial.log` / `qemu.pid` | `launch-qemu.sh` | 串口日志与 pidfile |
| `report.log` | `verify.sh` | 验证报告 |
| `guest-check.log` | `verify.sh` | 验证机内检查的原始输出（用于计数与排查） |
| `http-token.txt` | `verify.sh` | 随机生成的对内 HTTP Bearer token（0600） |
| `vm-api-key.txt` | `verify.sh` | 占位 key（没提供真实 key 时） |

## guest-check.sh 做了什么

验证机内部脚本（由 `verify.sh` 上传到 `/tmp` 并用 root 执行），断言写法沿用
`irisos/vm-verify/run.sh`，只是去掉了 cloud-init/staging 安装部分：

1. 确认镜像内 `/usr/libexec/irisos/provision.sh` 可执行、`irisos.toml` 不含 `api_key`；
2. 把上传的 HTTP token 安装成 `/var/lib/iris-infer/iris-infer-http-token`（0600，属主
   `iris-infer`）；
3. 跑 `provision.sh --api-key-file ... --ssh-key-file ...`（可选 `--config-file`），
   打印并断言 `PROVISION_RC=0`。用占位 key 时模型调用会失败，标 `INFO` 不算失败；
4. 断言主用户存在、登录 shell 为 `/usr/bin/irish`（`wheel` 组只标 `INFO`：那是
   `to-qcow2.sh` 注入的 fixture，不是 `provision.sh` 的产品行为）；
   `/etc/irisos/irisos.toml` 为 0600 且无 `api_key`；`/run/iris/sockets` 为
   3775/`iris-services` 且四个套接字 0660；`iris-infer` 与四个用户单元 active；
5. 断言沙箱镜像归档存在且 >= 10 MiB、`iris-boxes` 环境含 `IRIS_BOXES__IMAGE_ARCHIVE`
   与租户 `iris`（`IRIS_BOXES__TENANTS`）、`iris` 能 `podman load` 归档、
   `iris-infer` 的 boxes 自动注入环境（没显式写时标 INFO，用二进制默认值）；
6. 断言 UDS 与对外 HTTP 的 `/healthz`、401、鉴权、`/cards` 增删改查（200/201/204/400/409）、
   卡片更新同步到 A2A agent-card、A2A `SendMessage`、重启 `iris-infer` 后卡片持久化；
7. 断言 `irish -c`（普通命令与算术展开）、`irish -p`（模型失败标 INFO）、`sshd` active。

镜像只显式装了 `python3`（不保证有 `curl`），所以验证机内的 HTTP 请求用脚本内嵌的
`python3` 客户端（写到 `/tmp/iris-http.py`），支持 TCP 与 Unix 套接字。

## config.toml 的来源与需要本机确认的点

- `config.toml` 按 bootc-image-builder 官方 README 的 Customizations 示例写：
  `[[customizations.user]]` 的 `name` / `key` / `password` / `groups = ["wheel"]`。
- **没有写 `shell` 字段**：`user` 的登录 shell 由首次启动的 `provision.sh` 改成
  `/usr/bin/irish`，不依赖 BIB 是否支持该字段。
- `password` 写的是**明文**（官方示例也是明文，BIB 负责哈希）；若你本机的 BIB 版本要求
  预先加密的字符串，改成 `openssl passwd -6` 的输出。
- 本次未实跑 BIB，下列参数请在你本机用 `podman run ... bootc-image-builder:latest --help`
  核对：`--local`、`--type qcow2`、`--config /config.toml`（已在本机确认：该版本没有 `-t` 简写），以及产出路径是
  `qcow2/disk.qcow2` 还是 `disk.qcow2`（脚本两种都兼容）。
- 已知 BIB 对 SELinux/容器存储的要求：`--privileged`、
  `--security-opt label=type:unconfined_t`、挂载
  `/var/lib/containers/storage:/var/lib/containers/storage`（`--local` 必需）；
  `/run/libpod` 在部分环境下需要，脚本在宿主存在该目录时自动挂上。旧的 `podman run`
  文档还会带 `-v /var/lib/containers/storage` 之外的 `/var/lib/containers/storage` 相关
  选项；这里按官方当前示例最小化。

## 已知限制

- **bootc 镜像默认没有 root 密码，也没有本地用户**：不注入用户就无法登录，也无法
  `sudo` 跑 `provision.sh`。本工具通过 `config.toml` 注入主用户 `iris`（SSH 公钥、随机
  密码、wheel 组），密码原文在 `irisos/dist/bootc-verify/iris-password.txt`（0600，
  只在 gitignore 的 `dist` 下）。`verify.sh` 的 `sudo -S` 完全依赖这个注入：没有
  wheel 组与密码就无法在验证机里以 root 跑 `guest-check.sh`。
- 不验证 bootc 的升级/回滚（`bootc upgrade`/`rollback`）、`bootc container lint` 之外的
  镜像内容、TPM2 凭证轮换、真实云端元数据。
- 验证机的登录 shell 在 provisioning 后是 `/usr/bin/irish`，`ssh` 的远程命令会经
  `irish -c` 执行；验证驱动只传简单命令，不依赖管道/重定向的 shell 特性。
- 对外 HTTP 项依赖镜像内烘进去的 `irisos.toml` 已开启 `[infer.http]`；没开启时这些项
  会 FAIL，请先更新 `irisos.toml` 并用 `build.sh` 重建镜像。
- 没提供真实 API key 时用占位 key：模型调用会失败并标 `INFO`；真实 key 用
  `BOOTC_API_KEY_FILE` 指定（或放 `irisos/dist/vm-api-key.txt`），不要入库。
- 转换出的 qcow2 属主可能是 root（BIB 容器以 root 运行）；`to-qcow2.sh` 会尝试
  `sudo -n chown`，不可用时需按提示手动改，否则 `launch-qemu.sh` 会拒绝启动。
- 本地 `qemu` 默认用 SeaBIOS 启动 BIB 产出的 qcow2；若你的机器只能 UEFI 启动，需要自行
  改 `launch-qemu.sh` 加 OVMF 固件。
- 验证机跑完即弃会保留在 qcow2 里（不像 `irisos/vm-verify/` 用叠加盘每次重建）；
  想回到干净状态就重新跑 `to-qcow2.sh`。
