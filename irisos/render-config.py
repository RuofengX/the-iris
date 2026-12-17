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

还有两个辅助模式：
  --strip-secrets OUT   删掉 api_key 后写出一份可烤进镜像的 TOML；
                        镜像、staging、命令行里都不出现密钥。
                        其它字面凭据（infer.default_mcp 的 authorization/headers）
                        在校验处直接拒绝，因为它们同样会被渲染进镜像与 drop-in。
  --check               只校验并渲染到临时目录，不写 --root。

uid 列表里可以写数字，也可以写符号 "root"/"primary"/"breakglass"/"infer"，
由上面三个 --*-uid（root 恒为 0）解析成实际 uid；这样 TOML 不用写死不同
机器各不相同的大 uid。
"""

from __future__ import annotations

import argparse
import json
import os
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
PROVIDER_IGNORED = {"api_key"}

INFER_KEYS = {
    "socket": "SOCKET",
    "db": "DB",
    "cards_db": "CARDS_DB",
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
}

BOXES_KEYS = {
    "socket_path": "SOCKET_PATH",
    "socket_dir": "SOCKET_DIR",
    "podman_socket": "PODMAN_SOCKET",
    "podman_timeout_secs": "PODMAN_TIMEOUT_SECS",
    "image": "IMAGE",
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


def _resolve_uids(value, uid_map, field):
    if not isinstance(value, list):
        raise ConfigError(f"{field} 必须是 uid 数组")
    out = []
    for item in value:
        if isinstance(item, bool):
            raise ConfigError(f"{field} 里的 uid 不能是布尔")
        if isinstance(item, int):
            out.append(item)
        elif isinstance(item, str) and item in uid_map:
            out.append(uid_map[item])
        else:
            names = "、".join(sorted(uid_map))
            raise ConfigError(
                f"{field} 里的 uid 只能是数字或符号 {names}，实际是 {item!r}"
            )
    return out


def _provider_env(provider, prefix, path):
    _expect_table(provider, path)
    _check_unknown(provider, PROVIDER_KEYS, path, PROVIDER_IGNORED)
    env = {}
    for key, env_key in PROVIDER_KEYS.items():
        if key in provider:
            env[f"{prefix}__{env_key}"] = provider[key]
    return env


def render_env(data, uid_map, primary_user):
    """把解析后的 TOML 数据翻译成各单元的环境变量映射。"""
    _expect_table(data, "根")
    allowed_top = {"provider", "providers", "infer", "irish", "boxes", "skill", "khala", "api_key"}
    _check_unknown(data, allowed_top, "根")
    envs = {"infer": {}, "boxes": {}, "skill": {}, "khala": {}, "irish": {}}

    if "provider" in data:
        envs["infer"].update(_provider_env(data["provider"], "IRIS_INFER__PROVIDER", "provider"))
    if "providers" in data:
        providers = _expect_table(data["providers"], "providers")
        for name, provider in providers.items():
            if not name or any(ch in name for ch in ".__"):
                raise ConfigError(f"providers 名字不合法：{name!r}")
            prefix = f"IRIS_INFER__PROVIDERS__{name.upper()}"
            envs["infer"].update(_provider_env(provider, prefix, f"providers.{name}"))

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
                clean.append(dict(agent))
            envs["infer"]["IRIS_INFER__AGENTS"] = clean
        if "default_mcp" in infer:
            default_mcp = infer["default_mcp"]
            if not isinstance(default_mcp, list):
                raise ConfigError("infer.default_mcp 必须是 MCP 配置数组")
            clean = []
            for index, mcp in enumerate(default_mcp):
                path = f"infer.default_mcp[{index}]"
                _expect_table(mcp, path)
                forbidden = {"command", "args", "env", "cwd"} & set(mcp)
                if forbidden:
                    raise ConfigError(
                        f"{path} 只支持 HTTP MCP 服务，不能包含：{', '.join(sorted(forbidden))}"
                    )
                credential = MCP_CREDENTIAL_KEYS & set(mcp)
                if credential:
                    raise ConfigError(
                        f"{path} 不能包含字面凭据：{', '.join(sorted(credential))}"
                        "（default_mcp 会写进镜像与 systemd drop-in；需要凭据的 MCP"
                        "请由调用方在请求 metadata 的 iris.mcp 里提供）"
                    )
                if not str(mcp.get("url", "")).strip():
                    raise ConfigError(f"{path} 需要 url")
                clean.append(dict(mcp))
            envs["infer"]["IRIS_INFER__DEFAULT_MCP"] = clean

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
            if key == "podman_socket" and isinstance(value, str):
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
            path = f"boxes.tenants.{tenant}"
            item = _expect_table(item, path)
            _check_unknown(item, {"uids"}, path)
            tenant_item = dict(item)
            if "uids" in tenant_item:
                tenant_item["uids"] = _resolve_uids(tenant_item["uids"], uid_map, f"{path}.uids")
            clean[tenant] = tenant_item
        envs["boxes"]["IRIS_BOXES__TENANTS"] = clean
    else:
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
            if key in khala:
                envs["khala"][f"IRIS_KHALA__{env_key}"] = khala[key]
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
    if "'" not in value and "\n" not in value:
        return f"'{value}'"
    escaped = value.replace("\\", "\\\\").replace('"', '\\"').replace("\n", "\\n")
    return f'"{escaped}"'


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
        if name in ("skill", "khala") and not env:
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
    """返回不带 api_key 的副本。

    default_mcp 的 authorization/headers 在 render_env 的校验处直接拒绝，
    所以通过校验的配置里没有其它字面凭据。
    """
    import copy

    clean = copy.deepcopy(data)
    clean.pop("api_key", None)
    if isinstance(clean.get("provider"), dict):
        clean["provider"].pop("api_key", None)
    if isinstance(clean.get("providers"), dict):
        for provider in clean["providers"].values():
            if isinstance(provider, dict):
                provider.pop("api_key", None)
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
            # 先校验再写，避免把坏配置带进镜像。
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
