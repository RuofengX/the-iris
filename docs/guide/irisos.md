# irisOS 部署指南

irisOS 基于 Fedora bootc 45：服务二进制放 `/usr/bin`，由 systemd 把各进程编排在一起；每个 crate 一个进程，只从自己的环境变量读配置——配置就写在各自 systemd 单元的 `Environment=` 里（需要拼数字 uid 的 drop-in 由 `provision.sh` 写），改配置 = 改单元或用 drop-in + 重启那个服务。没有配置文件，也没有配置分发。API key 只通过 systemd credentials 交给系统服务 `iris-infer.service`；主用户 `iris` 与 `root` 的登录 shell 都是 `/usr/bin/irish`，break-glass 管理员 `iris-admin` 保留 `/bin/bash`。

部署文件都在 [`irisos/`](../../irisos/README.md)：

- 镜像定义：`irisos/Containerfile`
- 每个进程一个 systemd 单元：`irisos/systemd/system/iris-infer.service`、`irisos/systemd/user/iris-{skill,khala,boxes}.service`（配置就是单元里的 `Environment=`，变量表见 [`docs/design/config.md`](../design/config.md)）
- 系统用户/目录：`irisos/sysusers/iris.conf`、`irisos/tmpfiles/iris.conf`
- 首次启动 provisioning：`irisos/provision.sh`

完整的构建/安装步骤、A2A 接线与 boxes 租户授权、改配置（systemd 单元）、密钥注入与轮换、升级回滚、验收检查清单、与各服务的对接约定与已知风险，见 [`irisos/README.md`](../../irisos/README.md)。

决策与风险背景见 [`docs/research/overview.md`](../research/overview.md) 与 [`docs/research/irisos.md`](../research/irisos.md)。

当前状态：

- 工作区的六个 crate（`core`、`infer`、`irish`、`khala`、`skill`、`boxes`）已实现，不是空桩；配置走环境变量。
- 部署文件做过静态校验；用 Fedora Cloud 45 镜像在 libvirt VM 里跑过 `provision.sh`，`iris-infer` 与三个用户服务 active，`irish -c` 可用；用真实模型端点跑通本机 A2A 推理链路。
- **bootc 镜像本身尚未实际启动验证**（构建与 lint 已在容器里做过，bootc-image-builder 在当前环境跑不了）；rootless Podman 的 boxes 沙箱、SELinux、SSH 交互与 scp/sftp 也尚未上机验证。详见 [`irisos/README.md`](../../irisos/README.md) 的「校验与未验证项」。
