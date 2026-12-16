# irisOS 部署指南

irisOS 基于 Fedora bootc 45：服务二进制放 `/usr/bin`，由 systemd 部署；各模块读自己的配置文件（`infer.toml`、`khala.toml`、`irish.toml`、`skill.toml`、`boxes.toml`），由 irisOS 从 `/etc/iris/irisos.toml` 分发；模型非敏感配置也走内核 cmdline 的 `irisos.*`，API key 只通过 systemd credentials 交给系统服务 `iris-infer.service`；主用户 `iris` 的登录 shell 是 `/usr/bin/irish`，root 与 break-glass 管理员保留 bash。

部署文件都在 [`irisos/`](../../irisos/README.md)：

- 镜像定义：`irisos/Containerfile`
- systemd 单元：`irisos/systemd/system/iris-infer.service`、`irisos/systemd/user/iris-{skill,khala,boxes}.service`
- 启动参数：`irisos/kargs/10-iris.toml`
- 集成配置：`irisos/config/irisos.toml`（安装到 `/usr/share/iris/irisos.toml`；provision 复制为 `/etc/iris/irisos.toml` 后分发到各模块的 `/etc/iris/{infer,khala,irish,skill,boxes}.toml`）
- 系统用户/目录：`irisos/sysusers/iris.conf`、`irisos/tmpfiles/iris.conf`
- 首次启动 provisioning：`irisos/provision.sh`

完整的构建/安装步骤、A2A 接线、kargs 覆盖、密钥注入与轮换、升级回滚、验收检查清单、对其他 worker 实现的假设清单与已知风险，见 [`irisos/README.md`](../../irisos/README.md)。

决策与风险背景见 [`docs/research/overview.md`](../research/overview.md) 与 [`docs/research/irisos.md`](../research/irisos.md)。

当前状态：

- 工作区的六个 crate（`core`、`infer`、`irish`、`khala`、`skill`、`boxes`）已实现，不是空桩；`core` 的 cmdline 配置源与凭证文件读取已落地。
- 部署文件做过静态校验；用 Fedora Cloud 45 镜像在 libvirt VM 里跑过 `provision.sh`，`iris-infer` 与三个用户服务 active，`irish -c` 可用；用本地 mock 模型端点跑通过真实 A2A 推理链路。
- **bootc 镜像本身尚未实际启动验证**（构建与 lint 已在容器里做过，bootc-image-builder 在当前环境跑不了）。详见 [`irisos/README.md`](../../irisos/README.md) 的「校验与未验证项」。
