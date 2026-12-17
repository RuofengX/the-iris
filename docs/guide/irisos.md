# irisOS 部署指南

irisOS 基于 Fedora bootc 45：服务二进制放 `/usr/bin`，由 systemd 把各进程编排在一起；每个 crate 一个进程，只从自己的环境变量读配置。部署配置的唯一来源是仓库根的 `irisos.toml`（字段全集见 `irisos.example.toml`）；`provision.sh` 调用 `irisos/render-config.py` 把它渲染成各服务的 `/etc/systemd/.../10-config.conf` 与 `irish` 的 `/etc/profile.d/60-iris-irish.sh`，改配置 = 改 `irisos.toml` 后重跑 `provision.sh --config-file <path>` 或重新构建镜像。首次启动在注入 provider API key 前 `iris-infer.service` 会因缺少加密凭证启动失败，先运行 `provision.sh` 并按密钥注入流程写凭证；API key 只通过 systemd credentials 交给系统服务 `iris-infer.service`；主用户 `iris` 与 `root` 的登录 shell 都是 `/usr/bin/irish`，break-glass 管理员 `iris-admin` 保留 `/bin/bash`。

部署文件都在 [`irisos/`](../../irisos/README.md)：

- 镜像定义：`irisos/Containerfile`
- 每个进程一个 systemd 单元：`irisos/systemd/system/iris-infer.service`、`irisos/systemd/user/iris-{skill,khala,boxes}.service`（单元里的 `Environment=` 是默认值，实际配置由 `irisos.toml` 渲染的 drop-in 覆盖；变量表见 [`docs/design/config.md`](../design/config.md)）
- 配置渲染与镜像构建：`irisos/render-config.py`、`.agents/skills/irisos-build/SKILL.md`（用户只提供仓库根的 `irisos.toml`）
- 系统用户/目录：`irisos/sysusers/iris.conf`、`irisos/tmpfiles/iris.conf`
- 首次启动 provisioning：`irisos/provision.sh`
- khala 写端点写凭据：在 `irisos.toml` 的 `[khala]` 写 `write_token_file = "<路径>"`（可写 `~`），`render-config.py` 渲染成 `IRIS_KHALA__WRITE_TOKEN_FILE`；启用后写端点（`<socket>.write`）每个请求都要 `Authorization: Bearer <写凭据>`。token 只放在文件里（普通文件、0600 或 0400、非空无空白，属主为主用户；`provision.sh` 在文件不存在时自动生成随机 token，不覆盖已有文件、不打印内容），镜像、systemd 单元、drop-in 与 `irisos.toml` 都不含 token 值；不配置则写端点不鉴权（启动打印警告，向前兼容），生产部署应配置。调用方从该文件读取 token 后放进请求 metadata 的 `iris.mcp[].authorization`；详见 [`irisos/README.md`](../../irisos/README.md) 与 [`docs/guide/khala.md`](khala.md)
- 自带沙箱镜像：镜像构建时导出 `quay.io/fedora/fedora-minimal:42`（固定
digest）的 docker-archive 烘到 `/usr/share/iris/boxes/sandbox-image.tar`，
  `iris-boxes.service` 默认 `IRIS_BOXES__IMAGE`/`IRIS_BOXES__IMAGE_ARCHIVE`，
  boxes 本地缺镜像时先从归档导入，不访问外网（`allow_image_pull` 默认 false）；
  换镜像/换归档看 [`irisos/README.md`](../../irisos/README.md) §3.4 与
  `[boxes].image` / `image_archive`
- 本机端到端验证机（纯 qemu，不依赖 libvirt）：`irisos/vm-verify/`（Fedora Cloud + cloud-init）与 `irisos/bootc-verify/`（宿主 rootful podman + `bootc-image-builder` 产出的真 bootc qcow2）；步骤见各自的 README，说明见 [`irisos/README.md`](../../irisos/README.md) §12

完整的构建/安装步骤、A2A 接线与 boxes 租户授权、改配置（systemd 单元）、密钥注入与轮换、升级回滚、验收检查清单、与各服务的对接约定与已知风险，见 [`irisos/README.md`](../../irisos/README.md)。

决策与风险背景见 [`docs/research/overview.md`](../research/overview.md) 与 [`docs/research/irisos.md`](../research/irisos.md)。

当前状态：

- 工作区的六个 crate（`core`、`infer`、`irish`、`khala`、`skill`、`boxes`）已实现，不是空桩；配置来自 `irisos.toml`，由 provision 渲染成 systemd drop-in；crate 仍只读环境变量。
- 部署文件做过静态校验；用 Fedora Cloud 45 镜像在 `irisos/vm-verify` 的纯 qemu 验证机里跑过 `provision.sh`，`iris-infer` 与三个用户服务 active，`irish -c` 可用；用真实模型端点跑通本机 A2A 推理链路。验证机不依赖 libvirt，也不要用 libvirt session 域（会与正在使用的虚拟机共用 `virtqemud`，空闲超时会停掉全部域）。
- **bootc 镜像已用纯 qemu 真机启动验证**（宿主 rootful podman 构建 + `bootc-image-builder` 转 qcow2 + `irisos/bootc-verify/verify.sh`：`PASS=62 FAIL=0`，含四服务 active、UDS/对外 HTTP A2A、卡片 CRUD 重启持久、boxes 跨 UID 注入、`irish -c`，并在 SELinux enforcing 下跑通两个真实 Podman 集成测试）；仍未验：bootc 升级/回滚、真实模型 key、SSH 交互/scp/sftp。详见 [`irisos/README.md`](../../irisos/README.md) 的「校验与未验证项」。
