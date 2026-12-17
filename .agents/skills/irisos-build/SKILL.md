---
name: irisos-build
description: 用仓库根的 irisos.toml 生成 systemd 配置并构建 irisOS bootc 镜像（含五个二进制、单元、配置渲染器与首次启动 provisioning）。
---

# 构建 irisOS 镜像

用户只需要提供仓库根的 `irisos.toml`（字段全集见 `irisos.example.toml`），本 skill 负责校验配置、剥离密钥、构建二进制并打包镜像。

## 前置条件

- 在仓库的 nix devShell 中运行（需要 `cargo`、`python3`；构建镜像时还需宿主或环境里有 `podman`）。
- 仓库根已有 `irisos.toml`；没有就复制 `irisos.example.toml` 并填入真实字段。
- `irisos.toml` 里的 `provider.api_key` 只用于本地测试 VM；**不会进入镜像**。构建脚本会把它剥离，镜像里只保留 `api_key_file`/`api_key_env` 这类密钥引用。

## 步骤

1. 在仓库根执行：

   ```sh
   bash .agents/skills/irisos-build/scripts/build.sh
   ```

   可选环境变量：
   - `TAG`：镜像标签，默认 `irisos:dev`。
   - `BASE_IMAGE`：固定 digest 的 bootc 基础镜像；默认用 Containerfile 里固定的 digest（非 `@sha256:` 形式会被构建期拒绝）。
   - `IRISOS_SKIP_CARGO=1`：跳过 `cargo build --release --locked`（复用已有产物）。
   - `IRISOS_SKIP_PODMAN=1`：只生成配置、构建二进制与 staging 文件，不执行 `podman build`。
   - `IRISOS_SKIP_SANDBOX_IMAGE=1`：跳过沙箱镜像归档（`Containerfile` 的 `COPY dist/boxes-image.tar` 会因此构建失败，只在已自行备好归档时用）。
   - `IRISOS_SANDBOX_IMAGE` / `IRISOS_SANDBOX_IMAGE_DIGEST`：换沙箱镜像（镜像名与 `sha256:...`）；默认用脚本里固定的 `quay.io/fedora/fedora-minimal:42` 与 digest。

2. 脚本会：
   - 校验 `irisos.toml` 并生成无密钥副本 `irisos/dist/irisos.toml`（经 `irisos/render-config.py --strip-secrets`）；
   - 执行 `cargo build --release --locked`，把 `irish`/`khala`/`infer`/`skill`/`boxes` 安装到 `irisos/dist/`；
   - 准备沙箱镜像归档 `irisos/dist/boxes-image.tar`（docker-archive）：文件已存在就复用，否则按固定 digest 用 `skopeo copy`（回退为 `podman pull` + `podman save --format docker-archive`）导出；
   - 执行 `podman build -f irisos/Containerfile -t "$TAG" irisos/`（把归档 COPY 进镜像的 `/usr/share/iris/boxes/sandbox-image.tar`）。

3. 镜像首次启动后，由管理员运行 provisioning 完成本机用户/系统服务创建与配置渲染：

   ```sh
   sudo /usr/libexec/irisos/provision.sh --api-key-file /path/to/key
   ```

   它会用 `irisos/render-config.py` 把镜像内的无密钥 `irisos.toml` 渲染成各服务的 `/etc/systemd/.../10-config.conf` 与 `/etc/profile.d/60-iris-irish.sh`，并把 provider key 经 `systemd-creds` 写入 `/var/lib/iris/credstore/iris-infer-api-key`。密钥只存在于该加密凭证里，不写镜像、不写内核 cmdline。

## 注意

- 不要把含真实 `api_key` 的 `irisos.toml` 提交进 git（根 `.gitignore` 已忽略 `/irisos.toml`）。
- 渲染器的字段映射与 `docs/design/config.md` 对应；未知字段会让脚本直接报错。
- 沙箱镜像归档 `irisos/dist/boxes-image.tar` 由 `build.sh` 产出并 COPY 进镜像；VM 验证机（`irisos/vm-verify/stage.sh`）也用同一份归档，跑 `stage.sh` 前先跑 `build.sh`（或只产出归档）。换镜像时同时改 `IRISOS_SANDBOX_IMAGE` 与 `IRISOS_SANDBOX_IMAGE_DIGEST`（或脚本里的常量），并同步 `irisos.example.toml` 的 `[boxes].image` 与 `irisos-boxes.service` 的默认值；归档里打进去的 tag 必须等于 `[boxes].image`。
- 本 skill 只构建镜像；本地测试 VM 用本地脚本（`irisos/dist/vm/boot.sh`，不入库）（会读取同一份 `irisos.toml`）。
