# boxes：薄沙箱连接器

`boxes` 不管理容器生命周期，只通过一条进入目标环境的命令行 `command` 把目标环境映射为 MCP 工具。

## 配置

沙箱配置只需 `command`（字符串或参数数组），例如：

- `bash` / `powershell -NoProfile`：本地 shell；
- `ssh user@host`：远端主机（自动补 `BatchMode=yes`）；
- `podman exec -i box` / `docker exec -i box`：已有容器（自动补 `-i`、拒绝 `-t`）；
- `wsl -d Ubuntu -e sh` / `cua sb exec dev`：任何能起子进程并读写 stdin/stdout 的前缀。

可选高级字段：`cwd`（目标工作目录覆盖，默认用目标 shell 启动后的默认目录，不探测 `/workspace`）、`copy`（自定义二进制复制命令模板 `upload`/`download`，支持 `{local}`/`{remote}`）。

环境变量见 [`docs/prd/boxes.md`](../../docs/prd/boxes.md) 与 [`docs/design/config.md`](../../docs/design/config.md)。

## 用法

本 crate 是宿主内嵌库（不再有 `boxes serve` 二进制）：

- `Service::new(Config)` 创建连接器实例（自动含不可删的 `default` 本地沙箱）；
- `service.create_sandbox(name, command)` 动态注册沙箱（配了 `state_dir` 会落盘 `sandboxes.json`），`delete_sandbox(name)` 只移除连接配置不碰目标文件；
- `boxes::daemon::http_router(DaemonBackend::local(service), HttpTenants, HttpToken)` 生成 `/tenants/{name}/mcp` 与 `/sandboxes` 回环路由；
- `Service` 实现 `core::save_space::SandboxWriter`，可直接注入 `SaveSpace::with_sandbox_writer` 供 `browser_save` 等写沙箱。

## 工具

每个沙箱端点暴露 10 个工具：`shell`、7 个 `fs_*`（`fs_read`/`fs_write`/`fs_list`/`fs_stat`/`fs_mkdir`/`fs_remove`/`fs_edit`）以及 `fs_push`/`fs_pull`（二进制直接流传输并计算 sha256，不经过模型上下文）。`sandbox_list`/`sandbox_create`/`sandbox_info`/`sandbox_delete` 由宿主聚合层提供。

工具描述与 `shell` 的 `command` 参数会按沙箱探测到的 shell（Bash/POSIX sh、Fish、PowerShell、cmd）明确写出对应语法，避免模型拿 bash 语法去跑 PowerShell。二进制复制默认优先用 `podman cp`/`docker cp`/SFTP/本地复制，失败自动回退 stdin/stdout 原始流；内置失效开关 `IRIS_BOXES__PERSISTENT_SHELL=off` 可关掉常驻元数据通道复用。

## 测试

无需容器引擎：测试直接使用本地 `sh`/`bash` 验证全部工具、分页拼接、会话、二进制复制、自定义模板、HTTP 鉴权与方言描述。

```sh
cargo test -p boxes
```
