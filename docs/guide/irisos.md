# irisOS 部署指南

irisOS 基于 Fedora bootc 45：服务二进制放 `/usr/bin`，由 systemd 部署；模型非敏感配置走内核 cmdline 的 `irisos.*`，API key 只通过 systemd credentials 交给系统服务 `iris-infer.service`；主用户 `iris` 的登录 shell 是 `/usr/bin/irish`，root 与 break-glass 管理员保留 bash。

部署文件都在 [`irisos/`](../../irisos/README.md)：

- 镜像定义：`irisos/Containerfile`
- systemd 单元：`irisos/systemd/system/iris-infer.service`、`irisos/systemd/user/iris-{skill,khala,agentbox}.service`
- 启动参数：`irisos/kargs/10-iris.toml`
- 默认配置：`irisos/config/config.toml`
- 系统用户/目录：`irisos/sysusers/iris.conf`、`irisos/tmpfiles/iris.conf`
- 首次启动 provisioning：`irisos/provision.sh`

完整的构建/安装步骤、kargs 覆盖、密钥注入与轮换、升级回滚、验收检查清单、对其他 worker 实现的假设清单与已知风险，见 [`irisos/README.md`](../../irisos/README.md)。

决策与风险背景见 [`docs/research/overview.md`](../research/overview.md) 与 [`docs/research/irisos.md`](../research/irisos.md)。

当前状态：部署文件已准备并做过静态校验，**镜像尚未实际构建或在 bootc 主机上验证**；`infer`/`skill`/`agentbox` 仍是空桩，`irish` 尚未 shell 化，`iris-core` 的 cmdline 配置源与凭证文件读取由其他 worker 实现。在这些实现完成前，不能把本部署当作可登录、可用的成品系统。
