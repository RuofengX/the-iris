#!/usr/bin/env python3
"""把 irisos.toml 渲染成各服务的 systemd drop-in 与 irish 环境脚本。

irisos.toml 是部署配置的唯一来源；本脚本只把它翻译成进程实际读取的
IRIS_<CRATE>__<KEY> 环境变量，不读服务代码里的默认值。用法：

  render-config.py --config irisos.toml --root / \
      --primary-user iris --primary-uid 1001 \
      --breakglass-uid 1002 --infer-uid 990

输出（相对 --root）：
  etc/systemd/system/iris-infer.service.d/10-config.conf
  etc/systemd/user/iris-boxes.service.d/10-config.conf
  etc/systemd/user/iris-skill.service.d/10-config.conf
  etc/systemd/user/iris-khala.service.d/10-config.conf
  etc/profile.d/60-iris-irish.sh

某个服务没有任何环境变量时，它对应的 drop-in / profile 文件会被删掉（清理旧残留）。

还有两个辅助模式：
  --strip-secrets OUT   删掉 api_key 后写出一份可烤进镜像的 TOML；
                        镜像、staging、命令行里都不出现密钥。
                        其它字面凭据（infer.default_mcp 与卡片 mcp 的 authorization/headers）
                        在校验处直接拒绝，因为它们同样会被渲染进镜像与 drop-in。
  --check               只校验并渲染到临时目录，不写 --root。

uid 列表里可以写数字，也可以写符号 "root"/"primary"/"breakglass"/"infer"，
由上面三个 --*-uid（root 恒为 0）解析成实际 uid；uid 必须是 u32 范围内的非负整数。
这样 TOML 不用写死不同机器各不相同的大 uid。

校验规则（渲染与 --strip-secrets 共用）：
- 租户 id 与 crates/boxes 的 validate_tenant 一致：非空、最长 64 字符、首字符
  ASCII 字母或数字、其余只允许 ASCII 字母、数字、`_` 与 `-`（拒绝 `.`、`/`、空白）；
- `providers.<name>` 的名字只能是 `[a-z0-9_-]+` 且不含 `__`（运行期 figment 会把
  名字转小写，所以模型引用必须写小写，例如 `fast/模型名`，不能写 `Fast/模型名`）；
- `provider.api_key` 只接受顶层单 provider（供 provision 写 systemd 加密凭证）；
  `providers.*.api_key` 直接报错（多 provider 多密钥未实现）；
- `infer.default_mcp` 与卡片 `mcp` 里的 `authorization`/`headers` 直接报错（见 --strip-secrets）；
  其余字段严格对齐 crates/core 的 `McpConfig`（`deny_unknown_fields`）：未知字段、
  `transport` 不是 `"http"`、`prefix_tools` 不是布尔、`timeout_secs` 不是非负整数或 null、
  `url`/`socket`/`name` 不是字符串都报错；
- `[khala].write_token_file` 是写端点写凭据的文件路径（字符串，可写 `~`，由 khala 自己
  展开）：非空时渲染成 `IRIS_KHALA__WRITE_TOKEN_FILE`；空串或纯空白等于不启用写凭据，
  直接省略该变量（沿用单元默认，不写空行）；非字符串或含控制字符报错。token 本身
  永远不写进 irisos.toml、drop-in 或镜像，这里只渲染文件路径。
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shlex
import sys
import tempfile
import tomllib
from pathlib import Path


class ConfigError(Exception):
    """irisos.toml 里有未知字段或不合法的值。"""


PROVIDER_KEYS = {
    "model": "MODEL",
    "base_url": "BASE_URL",
    "api_key_env": "API_KEY_ENV",
    "api_key_file": "API_KEY_FILE",
    "timeout_secs": "TIMEOUT_SECS",
}
# 顶层 provider 的 api_key 允许存在，只用于 provision.sh 写加密凭证；
# 渲染与 --strip-secrets 都不会把它写进 drop-in 或镜像。
PROVIDER_IGNORED = {"api_key"}
PROVIDER_NAME = re.compile(r"[a-z0-9_-]+")
U32_MAX = 0xFFFFFFFF
U64_MAX = 0xFFFFFFFFFFFFFFFF
# 与 crates/boxes/src/tenant.rs 的 MAX_TENANT_LEN 对齐：boxes 启动时拒绝超长租户 id，
# 不在这里拦住会让 iris-boxes.service 起不来。
TENANT_MAX_LEN = 64

INFER_KEYS = {
    "socket": "SOCKET",
    "db": "DB",
    "cards_db": "CARDS_DB",
    "tasks_db": "TASKS_DB",
}
INFER_SPECIAL = {"agents", "default_mcp", "http"}
INFER_HTTP_KEYS = {
    "listen": "LISTEN",
    "token_file": "TOKEN_FILE",
    "public_url": "PUBLIC_URL",
}
INFER_HTTP_SPECIAL = {"boxes"}
INFER_HTTP_BOXES_KEYS = {
    "socket": "SOCKET",
    "tenant": "TENANT",
}
# McpConfig 里承载凭据的字段；它们不能写进 irisos.toml 的 default_mcp。
MCP_CREDENTIAL_KEYS = {"authorization", "headers"}
# 旧 stdio 配置的字段；McpConfig 已经不接受，这里单独给出更明确的报错。
MCP_STDIO_KEYS = {"command", "args", "env", "cwd"}
# crates/core 的 McpConfig 允许的非凭据字段（deny_unknown_fields）。渲染器不做
# 运行期类型转换：字段名写错、类型写错都会让 infer 启动时解析失败直接退出。
MCP_KEYS = {"name", "transport", "url", "socket", "prefix_tools", "timeout_secs"}
# McpConfig.transport 目前只有 http 一种取值。
MCP_TRANSPORT = "http"
AGENT_KEYS = {
    "id",
    "name",
    "description",
    "version",
    "model",
    "system_prompt",
    "temperature",
    "allow_self",
    "default",
    # 卡片自带的 MCP 列表（McpConfig 数组），与 default_mcp 同样的校验规则。
    "mcp",
}


def _clean_mcp_list(items, path):
    """校验并复制一份 MCP 配置数组（default_mcp 与卡片 mcp 共用）。

    字段集与类型对齐 crates/core 的 `McpConfig`（`deny_unknown_fields`）：
    MCP 条目会被渲染进 `10-config.conf` 由 infer 在启动时反序列化，校验比运行期松
    就等于把启动失败推迟到机器上。
    """
    if not isinstance(items, list):
        raise ConfigError(f"{path} 必须是 MCP 配置数组")
    clean = []
    for index, mcp in enumerate(items):
        item_path = f"{path}[{index}]"
        _expect_table(mcp, item_path)
        forbidden = MCP_STDIO_KEYS & set(mcp)
        if forbidden:
            raise ConfigError(
                f"{item_path} 只支持 HTTP MCP 服务，不能包含：{', '.join(sorted(forbidden))}"
            )
        credential = MCP_CREDENTIAL_KEYS & set(mcp)
        if credential:
            raise ConfigError(
                f"{item_path} 不能包含字面凭据：{', '.join(sorted(credential))}"
                f"（{path} 会写进镜像与 systemd drop-in；需要凭据的 MCP"
                "请由调用方在请求 metadata 的 iris.mcp 里提供）"
            )
        _check_unknown(mcp, MCP_KEYS, item_path)
        for key in ("name", "url", "socket"):
            if key in mcp and not isinstance(mcp[key], str):
                raise ConfigError(
                    f"{item_path}.{key} 必须是字符串，实际是 {type(mcp[key]).__name__}"
                )
        if "transport" in mcp and mcp["transport"] != MCP_TRANSPORT:
            raise ConfigError(
                f"{item_path}.transport 只支持 {MCP_TRANSPORT!r}，"
                f"实际是 {mcp['transport']!r}"
            )
        if "prefix_tools" in mcp and not isinstance(mcp["prefix_tools"], bool):
            raise ConfigError(
                f"{item_path}.prefix_tools 必须是布尔，实际是 {mcp['prefix_tools']!r}"
            )
        if "timeout_secs" in mcp:
            timeout = mcp["timeout_secs"]
            # McpConfig.timeout_secs 是 Option<u64>：接受 null 与非负整数，bool 不算整数。
            if timeout is not None and (
                isinstance(timeout, bool)
                or not isinstance(timeout, int)
                or timeout < 0
                or timeout > U64_MAX
            ):
                raise ConfigError(
                    f"{item_path}.timeout_secs 必须是非负整数或 null，实际是 {timeout!r}"
                )
        if not mcp.get("url", "").strip() and not mcp.get("socket", "").strip():
            raise ConfigError(f"{item_path} 需要 url 或 socket")
        clean.append(dict(mcp))
    return clean

BOXES_KEYS = {
    "socket_path": "SOCKET_PATH",
    "socket_dir": "SOCKET_DIR",
    "engine": "ENGINE",
    "engine_endpoint": "ENGINE_ENDPOINT",
    "engine_cli": "ENGINE_CLI",
    "engine_timeout_secs": "ENGINE_TIMEOUT_SECS",
    "image": "IMAGE",
    "image_archive": "IMAGE_ARCHIVE",
    "allow_image_pull": "ALLOW_IMAGE_PULL",
    "workspace_root": "WORKSPACE_ROOT",
    "idle_ttl_secs": "IDLE_TTL_SECS",
    "reaper_interval_secs": "REAPER_INTERVAL_SECS",
    "read_only_root": "READ_ONLY_ROOT",
    "network_mode": "NETWORK_MODE",
    "selinux_relabel": "SELINUX_RELABEL",
}

SKILL_KEYS = {
    "socket": "SOCKET",
    "socket_dir": "SOCKET_DIR",
    "db": "DB",
    "include_nested": "INCLUDE_NESTED",
    "cache_ttl_ms": "CACHE_TTL_MS",
    "page_size": "PAGE_SIZE",
    "read_only": "READ_ONLY",
    "dangerous": "DANGEROUS",
}
SKILL_SPECIAL = {"roots"}

KHALA_KEYS = {
    "socket": "SOCKET",
    "db_dir": "DB_DIR",
    "node_socket_dir": "NODE_SOCKET_DIR",
    "socket_dir": "SOCKET_DIR",
    "retries": "RETRIES",
    "write_token_file": "WRITE_TOKEN_FILE",
}
KHALA_SPECIAL = {"a2a"}


def _expect_table(value, path):
    if not isinstance(value, dict):
        raise ConfigError(f"{path} 必须是表，实际是 {type(value).__name__}")
    return value


def _check_unknown(table, allowed, path, ignored=()):
    unknown = sorted(set(table) - set(allowed) - set(ignored))
    if unknown:
        raise ConfigError(
            f"{path} 有未知字段：{', '.join(unknown)}（允许：{', '.join(sorted(allowed))}）"
        )


def _env_value(value):
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, (str, int, float)):
        return str(value)
    if isinstance(value, (list, dict)):
        return json.dumps(value, ensure_ascii=False, separators=(",", ":"))
    raise ConfigError(f"不支持的配置值类型：{type(value).__name__}")


def _check_uid(value, field):
    if isinstance(value, bool) or not isinstance(value, int):
        raise ConfigError(f"{field} 必须是整数 uid，实际是 {value!r}")
    if value < 0 or value > U32_MAX:
        raise ConfigError(f"{field} 的 uid {value} 超出范围（必须是 0..={U32_MAX}）")
    return value


def _resolve_uids(value, uid_map, field):
    if not isinstance(value, list):
        raise ConfigError(f"{field} 必须是 uid 数组")
    out = []
    for item in value:
        if isinstance(item, bool):
            raise ConfigError(f"{field} 里的 uid 不能是布尔")
        if isinstance(item, int):
            out.append(_check_uid(item, field))
        elif isinstance(item, str) and item in uid_map:
            out.append(_check_uid(uid_map[item], f"{field} 的符号 {item}"))
        else:
            names = "、".join(sorted(uid_map))
            raise ConfigError(
                f"{field} 里的 uid 只能是数字或符号 {names}，实际是 {item!r}"
            )
    return out


def _validate_tenant(tenant, path):
    """按 crates/boxes 的租户规则校验（最长 64 字符、首字符字母数字、其余 ASCII 字母数字 _ -）。"""
    if not isinstance(tenant, str) or not tenant:
        raise ConfigError(f"{path} 的租户 id 不能为空")
    if len(tenant) > TENANT_MAX_LEN:
        raise ConfigError(
            f"{path} 的租户 id 过长：最多 {TENANT_MAX_LEN} 个字符，当前 {len(tenant)} 个"
            "（与 crates/boxes 的 MAX_TENANT_LEN 一致）"
        )
    if not (tenant[0].isascii() and tenant[0].isalnum()):
        raise ConfigError(
            f"{path} 的租户 id {tenant!r} 不合法：首字符必须是 ASCII 字母或数字"
        )
    for ch in tenant[1:]:
        if not (ch.isascii() and (ch.isalnum() or ch in "_-")):
            raise ConfigError(
                f"{path} 的租户 id {tenant!r} 不合法：含非法字符 {ch!r}"
                "（只允许 ASCII 字母、数字、下划线和连字符）"
            )


def _provider_env(provider, prefix, path, allow_api_key):
    _expect_table(provider, path)
    if "api_key" in provider and not allow_api_key:
        raise ConfigError(
            f"{path}.api_key 不支持：多 provider 多密钥尚未实现"
            "（只有顶层 [provider].api_key 用于 provision 写 systemd 加密凭证；"
            "命名 provider 的密钥请用 api_key_file / api_key_env）"
        )
    _check_unknown(
        provider, PROVIDER_KEYS, path, PROVIDER_IGNORED if allow_api_key else ()
    )
    env = {}
    for key, env_key in PROVIDER_KEYS.items():
        if key in provider:
            env[f"{prefix}__{env_key}"] = provider[key]
    return env


def render_env(data, uid_map, primary_user):
    """把解析后的 TOML 数据翻译成各单元的环境变量映射。"""
    _expect_table(data, "根")
    for symbol, uid in uid_map.items():
        _check_uid(uid, f"uid_map[{symbol}]")
    allowed_top = {"provider", "providers", "infer", "irish", "boxes", "skill", "khala", "api_key"}
    _check_unknown(data, allowed_top, "根")
    envs = {"infer": {}, "boxes": {}, "skill": {}, "khala": {}, "irish": {}}

    if "provider" in data:
        envs["infer"].update(
            _provider_env(data["provider"], "IRIS_INFER__PROVIDER", "provider", True)
        )
    if "providers" in data:
        providers = _expect_table(data["providers"], "providers")
        for name, provider in providers.items():
            if not PROVIDER_NAME.fullmatch(name) or "__" in name:
                raise ConfigError(
                    f"providers 名字不合法：{name!r}（只允许小写 ASCII 字母、数字、_ 和 -，"
                    "且不能包含 __；运行期会把名字转小写，模型引用写小写如 fast/模型名）"
                )
            prefix = f"IRIS_INFER__PROVIDERS__{name.upper()}"
            envs["infer"].update(
                _provider_env(provider, prefix, f"providers.{name}", False)
            )

    if "infer" in data:
        infer = _expect_table(data["infer"], "infer")
        _check_unknown(infer, set(INFER_KEYS) | INFER_SPECIAL, "infer")
        for key, env_key in INFER_KEYS.items():
            if key in infer:
                envs["infer"][f"IRIS_INFER__{env_key}"] = infer[key]
        if "http" in infer:
            http = _expect_table(infer["http"], "infer.http")
            _check_unknown(http, set(INFER_HTTP_KEYS) | INFER_HTTP_SPECIAL, "infer.http")
            for key, env_key in INFER_HTTP_KEYS.items():
                if key in http:
                    envs["infer"][f"IRIS_INFER__HTTP__{env_key}"] = http[key]
            if "boxes" in http:
                http_boxes = _expect_table(http["boxes"], "infer.http.boxes")
                _check_unknown(http_boxes, INFER_HTTP_BOXES_KEYS, "infer.http.boxes")
                for key, env_key in INFER_HTTP_BOXES_KEYS.items():
                    if key in http_boxes:
                        envs["infer"][f"IRIS_INFER__HTTP__BOXES__{env_key}"] = http_boxes[key]
        if "agents" in infer:
            agents = infer["agents"]
            if not isinstance(agents, list):
                raise ConfigError("infer.agents 必须是数组")
            clean = []
            for index, agent in enumerate(agents):
                path = f"infer.agents[{index}]"
                _expect_table(agent, path)
                _check_unknown(agent, AGENT_KEYS, path)
                entry = dict(agent)
                if "mcp" in agent:
                    entry["mcp"] = _clean_mcp_list(agent["mcp"], f"{path}.mcp")
                clean.append(entry)
            envs["infer"]["IRIS_INFER__AGENTS"] = clean
        if "default_mcp" in infer:
            envs["infer"]["IRIS_INFER__DEFAULT_MCP"] = _clean_mcp_list(
                infer["default_mcp"], "infer.default_mcp"
            )

    if "irish" in data:
        irish = _expect_table(data["irish"], "irish")
        _check_unknown(irish, {"a2a", "boxes", "host"}, "irish")
        if "a2a" in irish:
            a2a = _expect_table(irish["a2a"], "irish.a2a")
            _check_unknown(a2a, {"socket"}, "irish.a2a")
            if "socket" in a2a:
                envs["irish"]["IRIS_IRISH__A2A__SOCKET"] = a2a["socket"]
        if "boxes" in irish:
            boxes = _expect_table(irish["boxes"], "irish.boxes")
            _check_unknown(boxes, {"socket", "tenant"}, "irish.boxes")
            for key in ("socket", "tenant"):
                if key in boxes:
                    envs["irish"][f"IRIS_IRISH__BOXES__{key.upper()}"] = boxes[key]
        if "host" in irish:
            host = _expect_table(irish["host"], "irish.host")
            _check_unknown(host, {"socket_dir"}, "irish.host")
            if "socket_dir" in host:
                envs["irish"]["IRIS_IRISH__HOST__SOCKET_DIR"] = host["socket_dir"]

    boxes = _expect_table(data.get("boxes", {}), "boxes")
    _check_unknown(boxes, set(BOXES_KEYS) | {"shell", "tenants"}, "boxes")
    for key, env_key in BOXES_KEYS.items():
        if key in boxes:
            value = boxes[key]
            if key == "engine_endpoint" and isinstance(value, str):
                value = value.replace("${primary_uid}", str(uid_map["primary"]))
            envs["boxes"][f"IRIS_BOXES__{env_key}"] = value
    if "shell" in boxes:
        shell = _expect_table(boxes["shell"], "boxes.shell")
        _check_unknown(shell, {"default_timeout_secs"}, "boxes.shell")
        if "default_timeout_secs" in shell:
            envs["boxes"]["IRIS_BOXES__SHELL__DEFAULT_TIMEOUT_SECS"] = shell["default_timeout_secs"]
    if "tenants" in boxes:
        tenants = _expect_table(boxes["tenants"], "boxes.tenants")
        clean = {}
        for tenant, item in tenants.items():
            _validate_tenant(tenant, f"boxes.tenants.{tenant}")
            path = f"boxes.tenants.{tenant}"
            item = _expect_table(item, path)
            _check_unknown(item, {"uids"}, path)
            tenant_item = dict(item)
            if "uids" in tenant_item:
                tenant_item["uids"] = _resolve_uids(tenant_item["uids"], uid_map, f"{path}.uids")
            clean[tenant] = tenant_item
        envs["boxes"]["IRIS_BOXES__TENANTS"] = clean
    else:
        # 渲染器默认：省略 [boxes.tenants] 时给主用户一个租户，允许主用户与
        # iris-infer 访问（boxes 自身默认是 {}，只允许守护进程自身 uid）。
        _validate_tenant(primary_user, "--primary-user")
        envs["boxes"]["IRIS_BOXES__TENANTS"] = {
            primary_user: {"uids": [uid_map["primary"], uid_map["infer"]]}
        }

    if "skill" in data:
        skill = _expect_table(data["skill"], "skill")
        _check_unknown(skill, set(SKILL_KEYS) | SKILL_SPECIAL, "skill")
        for key, env_key in SKILL_KEYS.items():
            if key in skill:
                envs["skill"][f"IRIS_SKILL__{env_key}"] = skill[key]
        if "roots" in skill:
            roots = skill["roots"]
            if not isinstance(roots, list):
                raise ConfigError("skill.roots 必须是数组")
            clean = []
            for index, root in enumerate(roots):
                path = f"skill.roots[{index}]"
                _expect_table(root, path)
                _check_unknown(root, {"alias", "path", "writable", "include_hidden"}, path)
                clean.append(dict(root))
            envs["skill"]["IRIS_SKILL__ROOTS"] = clean

    if "khala" in data:
        khala = _expect_table(data["khala"], "khala")
        _check_unknown(khala, set(KHALA_KEYS) | KHALA_SPECIAL, "khala")
        for key, env_key in KHALA_KEYS.items():
            if key not in khala:
                continue
            value = khala[key]
            if key == "write_token_file":
                # 写凭据文件路径：khala 只接受字符串路径（~ 由 khala 展开）。
                # 空值等于不启用写端点鉴权：省略该变量，沿用单元默认（不写空行）。
                if not isinstance(value, str):
                    raise ConfigError(
                        "khala.write_token_file 必须是字符串路径，"
                        f"实际是 {type(value).__name__}"
                    )
                if not value.strip():
                    continue
                if any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in value):
                    raise ConfigError("khala.write_token_file 不能含控制字符")
            envs["khala"][f"IRIS_KHALA__{env_key}"] = value
        if "a2a" in khala:
            a2a = _expect_table(khala["a2a"], "khala.a2a")
            _check_unknown(a2a, {"socket"}, "khala.a2a")
            if "socket" in a2a:
                envs["khala"]["IRIS_KHALA__A2A__SOCKET"] = a2a["socket"]

    return envs


DROPINS = {
    "infer": "etc/systemd/system/iris-infer.service.d/10-config.conf",
    "boxes": "etc/systemd/user/iris-boxes.service.d/10-config.conf",
    "skill": "etc/systemd/user/iris-skill.service.d/10-config.conf",
    "khala": "etc/systemd/user/iris-khala.service.d/10-config.conf",
}


def _systemd_quote(value):
    # systemd 会对 Environment= 做说明符展开（%d、%i 等），字面 % 要写成 %%。
    value = str(value).replace("%", "%%")
    has_control = any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in value)
    if "'" not in value and not has_control:
        return f"'{value}'"
    # 含单引号或 C0 控制字符时用双引号，并按 systemd 的 C 风格转义写回；
    # 原始 \r / \n / \t / NUL 等不能直接留在 Environment= 行里。
    escaped = []
    for ch in value:
        if ch == "\\":
            escaped.append("\\\\")
        elif ch == '"':
            escaped.append('\\"')
        elif ch == "\n":
            escaped.append("\\n")
        elif ch == "\r":
            escaped.append("\\r")
        elif ch == "\t":
            escaped.append("\\t")
        elif ord(ch) < 0x20 or ord(ch) == 0x7F:
            escaped.append(f"\\x{ord(ch):02x}")
        else:
            escaped.append(ch)
    return '"' + "".join(escaped) + '"'


def _write_dropin(path, env, source):
    path.parent.mkdir(parents=True, exist_ok=True)
    lines = [
        f"# 由 irisos/render-config.py 从 {source} 生成；不要手改。",
        "[Service]",
    ]
    for key, value in env.items():
        lines.append(f"Environment={_systemd_quote(f'{key}={_env_value(value)}')}")
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    path.chmod(0o644)


def _write_irish_profile(path, env, source):
    if not env:
        path.unlink(missing_ok=True)
        return
    path.parent.mkdir(parents=True, exist_ok=True)
    lines = [
        f"# 由 irisos/render-config.py 从 {source} 生成；不要手改。",
    ]
    for key, value in env.items():
        lines.append(f"export {key}={shlex.quote(_env_value(value))}")
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    path.chmod(0o644)


def render_to_root(data, uid_map, primary_user, root, source):
    envs = render_env(data, uid_map, primary_user)
    for name, rel in DROPINS.items():
        env = envs[name]
        if not env:
            # 空配置不写只含 [Service] 的空 drop-in，并清掉同名的旧残留。
            (root / rel).unlink(missing_ok=True)
            continue
        _write_dropin(root / rel, env, source)
    _write_irish_profile(root / "etc/profile.d/60-iris-irish.sh", envs["irish"], source)
    return envs


def load_config(path):
    with open(path, "rb") as handle:
        try:
            return tomllib.load(handle)
        except tomllib.TOMLDecodeError as error:
            raise ConfigError(f"{path} 不是合法 TOML：{error}") from error


def strip_secrets(data):
    """返回不带顶层 api_key 的副本。

    只剥离根级与 `provider.api_key`（唯一被 provision 使用的密钥字段）；
    `providers.*.api_key` 不受支持，保留下来交给 render_env 明确报错，避免
    静默删掉后让用户以为密钥已经生效。default_mcp 的 authorization/headers
    同样在 render_env 的校验处直接拒绝，所以通过校验的配置里没有其它字面凭据。
    """
    import copy

    clean = copy.deepcopy(data)
    clean.pop("api_key", None)
    if isinstance(clean.get("provider"), dict):
        clean["provider"].pop("api_key", None)
    return clean


def _toml_key(key):
    if key and all(ch.isalnum() or ch in "_-" for ch in key):
        return key
    return json.dumps(key, ensure_ascii=False)


def _toml_value(value):
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, (int, float)):
        return str(value)
    if isinstance(value, str):
        return json.dumps(value, ensure_ascii=False)
    if isinstance(value, list):
        if all(not isinstance(item, (dict, list)) for item in value):
            return "[" + ", ".join(_toml_value(item) for item in value) + "]"
        return "[" + ", ".join(_toml_value(item) for item in value) + "]"
    if isinstance(value, dict):
        return "{ " + ", ".join(f"{_toml_key(k)} = {_toml_value(v)}" for k, v in value.items()) + " }"
    raise ConfigError(f"无法写出 TOML 值：{type(value).__name__}")


def dump_toml(data):
    """只用于重写 irisos.toml 的简单 TOML 序列化器（覆盖本配置的形状）。"""
    lines = []

    def emit_table(prefix, table):
        scalars = {
            k: v
            for k, v in table.items()
            if not isinstance(v, dict) and not (isinstance(v, list) and v and all(isinstance(i, dict) for i in v))
        }
        subtables = {
            k: v
            for k, v in table.items()
            if isinstance(v, dict) or (isinstance(v, list) and v and all(isinstance(i, dict) for i in v))
        }
        if scalars:
            if prefix:
                if lines and lines[-1] != "":
                    lines.append("")
                lines.append(f"[{'.'.join(_toml_key(p) for p in prefix)}]")
            for key, value in scalars.items():
                lines.append(f"{_toml_key(key)} = {_toml_value(value)}")
        for key, value in subtables.items():
            path = prefix + [key]
            if isinstance(value, dict):
                emit_table(path, value)
            else:
                for item in value:
                    if lines and lines[-1] != "":
                        lines.append("")
                    lines.append(f"[[{'.'.join(_toml_key(p) for p in path)}]]")
                    for k, v in item.items():
                        if isinstance(v, dict):
                            raise ConfigError("数组表里不支持嵌套表")
                        lines.append(f"{_toml_key(k)} = {_toml_value(v)}")

    emit_table([], data)
    return "\n".join(lines) + "\n"


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", default="/usr/libexec/irisos/irisos.toml")
    parser.add_argument("--root", default="/")
    parser.add_argument("--primary-user", default="iris")
    parser.add_argument("--primary-uid", type=int, default=1000)
    parser.add_argument("--breakglass-user", default="iris-admin")
    parser.add_argument("--breakglass-uid", type=int, default=1001)
    parser.add_argument("--infer-uid", type=int, default=990)
    parser.add_argument("--strip-secrets", metavar="OUT")
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args(argv)

    try:
        data = load_config(args.config)
        if args.strip_secrets:
            clean = strip_secrets(data)
            # 先校验再写，避免把坏配置带进镜像。providers.*.api_key 会在这里报错。
            render_env(
                clean,
                {
                    "root": 0,
                    "primary": args.primary_uid,
                    "breakglass": args.breakglass_uid,
                    "infer": args.infer_uid,
                },
                args.primary_user,
            )
            Path(args.strip_secrets).write_text(dump_toml(clean), encoding="utf-8")
            return 0
        uid_map = {
            "root": 0,
            "primary": args.primary_uid,
            "breakglass": args.breakglass_uid,
            "infer": args.infer_uid,
        }
        if args.check:
            with tempfile.TemporaryDirectory(prefix="irisos-render-") as tmp:
                render_to_root(data, uid_map, args.primary_user, Path(tmp), args.config)
            return 0
        render_to_root(data, uid_map, args.primary_user, Path(args.root), args.config)
        return 0
    except (ConfigError, OSError) as error:
        print(f"render-config: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
