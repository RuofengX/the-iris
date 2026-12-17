#!/usr/bin/env python3
"""irisos/render-config.py 的单元测试（python3 -m unittest discover -s irisos/tests）。"""

from __future__ import annotations

import importlib.util
import subprocess
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
MODULE_PATH = ROOT / "irisos" / "render-config.py"
EXAMPLE = ROOT / "irisos.example.toml"


def load_render_module():
    spec = importlib.util.spec_from_file_location("render_config", MODULE_PATH)
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)
    return module


RENDER = load_render_module()


class RenderConfigTests(unittest.TestCase):
    def setUp(self):
        self.example = ROOT / "irisos.example.toml"
        self.data = RENDER.load_config(self.example)
        self.uids = {"root": 0, "primary": 1001, "breakglass": 1002, "infer": 990}

    def test_示例完整渲染到系统_dropin(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            RENDER.render_to_root(self.data, self.uids, "iris", root, "irisos.toml")
            infer_conf = root / "etc/systemd/system/iris-infer.service.d/10-config.conf"
            self.assertIn("IRIS_INFER__PROVIDER__MODEL=deepseek-chat", infer_conf.read_text())
            self.assertIn("IRIS_INFER__PROVIDER__BASE_URL=https://api.deepseek.com/v1", infer_conf.read_text())
            self.assertIn("IRIS_INFER__CARDS_DB=/var/lib/iris-infer/cards.db", infer_conf.read_text())
            self.assertIn("IRIS_INFER__DEFAULT_MCP=[]", infer_conf.read_text())
            self.assertIn('"allow_self":false', infer_conf.read_text())
            # 示例不写 [infer.http]：对外 HTTP 默认不开。
            self.assertNotIn("IRIS_INFER__HTTP__", infer_conf.read_text())
            boxes_conf = root / "etc/systemd/user/iris-boxes.service.d/10-config.conf"
            self.assertIn("unix:///run/user/1001/podman/podman.sock", boxes_conf.read_text())
            self.assertIn(
                "IRIS_BOXES__IMAGE=quay.io/fedora/fedora-minimal:42",
                boxes_conf.read_text(),
            )
            self.assertIn(
                "IRIS_BOXES__IMAGE_ARCHIVE=/usr/share/iris/boxes/sandbox-image.tar",
                boxes_conf.read_text(),
            )
            self.assertIn('IRIS_BOXES__TENANTS={"iris":{"uids":[1001,990]}}', boxes_conf.read_text())
            self.assertIn("IRIS_BOXES__SHELL__DEFAULT_TIMEOUT_SECS=0", boxes_conf.read_text())
            skill_conf = root / "etc/systemd/user/iris-skill.service.d/10-config.conf"
            self.assertIn('"alias":"agents"', skill_conf.read_text())
            khala_conf = root / "etc/systemd/user/iris-khala.service.d/10-config.conf"
            self.assertIn("IRIS_KHALA__A2A__SOCKET=/run/iris/sockets/infer.sock", khala_conf.read_text())
            irish_profile = root / "etc/profile.d/60-iris-irish.sh"
            profile_text = irish_profile.read_text()
            self.assertIn("export IRIS_IRISH__A2A__SOCKET=/run/iris/sockets/infer.sock", profile_text)
            self.assertIn("export IRIS_IRISH__BOXES__SOCKET=/run/iris/sockets/boxes.sock", profile_text)
            self.assertIn("export IRIS_IRISH__BOXES__TENANT=iris", profile_text)
            # 密钥绝不进入生成的任何文件。
            for path in root.rglob("*"):
                if path.is_file():
                    self.assertNotIn("sk-请替换", path.read_text())

    def test_khala_write_token_file_渲染与空值清理(self) -> None:
        envs = RENDER.render_env(
            {"khala": {"write_token_file": "~/.config/irisos/khala-write-token"}},
            self.uids,
            "iris",
        )
        self.assertEqual(
            envs["khala"]["IRIS_KHALA__WRITE_TOKEN_FILE"],
            "~/.config/irisos/khala-write-token",
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            RENDER.render_to_root(
                {
                    "khala": {
                        "socket": "/run/iris/sockets/khala.sock",
                        "write_token_file": "/var/lib/iris/khala-write-token",
                    }
                },
                self.uids,
                "iris",
                root,
                "irisos.toml",
            )
            conf = (root / RENDER.DROPINS["khala"]).read_text(encoding="utf-8")
            self.assertIn(
                "IRIS_KHALA__WRITE_TOKEN_FILE=/var/lib/iris/khala-write-token", conf
            )
            # 空值（含纯空白）等于不启用写凭据：省略该变量，不写空行。
            RENDER.render_to_root(
                {
                    "khala": {
                        "socket": "/run/iris/sockets/khala.sock",
                        "write_token_file": "   ",
                    }
                },
                self.uids,
                "iris",
                root,
                "irisos.toml",
            )
            conf = (root / RENDER.DROPINS["khala"]).read_text(encoding="utf-8")
            self.assertIn("IRIS_KHALA__SOCKET=/run/iris/sockets/khala.sock", conf)
            self.assertNotIn("IRIS_KHALA__WRITE_TOKEN_FILE", conf)
            # 只有空的 write_token_file 时整个 khala drop-in 被清掉。
            RENDER.render_to_root(
                {"khala": {"write_token_file": ""}}, self.uids, "iris", root, "irisos.toml"
            )
            self.assertFalse((root / RENDER.DROPINS["khala"]).exists())
        for bad in (123, True, "/tmp/bad\npath"):
            with self.subTest(bad=bad):
                with self.assertRaises(RENDER.ConfigError):
                    RENDER.render_env(
                        {"khala": {"write_token_file": bad}}, self.uids, "iris"
                    )

    def test_boxes_image_archive_渲染(self) -> None:
        envs = RENDER.render_env(
            {
                "boxes": {
                    "image": "quay.io/fedora/fedora-minimal:42",
                    "image_archive": "/usr/share/iris/boxes/sandbox-image.tar",
                }
            },
            self.uids,
            "iris",
        )
        self.assertEqual(
            envs["boxes"]["IRIS_BOXES__IMAGE"], "quay.io/fedora/fedora-minimal:42"
        )
        self.assertEqual(
            envs["boxes"]["IRIS_BOXES__IMAGE_ARCHIVE"],
            "/usr/share/iris/boxes/sandbox-image.tar",
        )

    def test_缺省_tenants_按本机_uid_补默认(self) -> None:
        envs = RENDER.render_env({"infer": {"socket": "/tmp/infer.sock"}}, self.uids, "iris")
        self.assertEqual(
            envs["boxes"]["IRIS_BOXES__TENANTS"],
            {"iris": {"uids": [1001, 990]}},
        )

    def test_未知字段被拒(self) -> None:
        with self.assertRaises(RENDER.ConfigError):
            RENDER.render_env({"infer": {"not_a_field": 1}}, self.uids, "iris")
        with self.assertRaises(RENDER.ConfigError):
            RENDER.render_env({"infer": {"http": {"not_a_field": 1}}}, self.uids, "iris")
        with self.assertRaises(RENDER.ConfigError):
            RENDER.render_env(
                {"infer": {"http": {"boxes": {"not_a_field": 1}}}},
                self.uids,
                "iris",
            )
        with self.assertRaises(RENDER.ConfigError):
            RENDER.render_env({"boxes": {"not_a_field": 1}}, self.uids, "iris")
        with self.assertRaises(RENDER.ConfigError):
            RENDER.render_env(
                {"infer": {"default_mcp": [{"name": "x", "command": "/bin/sh"}]}},
                self.uids,
                "iris",
            )

    def test_cards_db_与_http_子表渲染(self) -> None:
        envs = RENDER.render_env(
            {
                "infer": {
                    "cards_db": "/var/lib/iris-infer/cards.db",
                    "tasks_db": "/var/lib/iris-infer/tasks.db",
                    "http": {
                        "listen": "127.0.0.1:8080",
                        "token_file": "/var/lib/iris-infer/iris-infer-http-token",
                        "public_url": "https://iris.example.invalid",
                        "boxes": {"socket": "/run/iris/sockets/boxes.sock", "tenant": "iris"},
                    },
                }
            },
            self.uids,
            "iris",
        )
        infer = envs["infer"]
        self.assertEqual(infer["IRIS_INFER__CARDS_DB"], "/var/lib/iris-infer/cards.db")
        self.assertEqual(infer["IRIS_INFER__TASKS_DB"], "/var/lib/iris-infer/tasks.db")
        self.assertEqual(infer["IRIS_INFER__HTTP__LISTEN"], "127.0.0.1:8080")
        self.assertEqual(infer["IRIS_INFER__HTTP__TOKEN_FILE"], "/var/lib/iris-infer/iris-infer-http-token")
        self.assertEqual(infer["IRIS_INFER__HTTP__PUBLIC_URL"], "https://iris.example.invalid")
        self.assertEqual(infer["IRIS_INFER__HTTP__BOXES__SOCKET"], "/run/iris/sockets/boxes.sock")
        self.assertEqual(infer["IRIS_INFER__HTTP__BOXES__TENANT"], "iris")
        # emit 成 drop-in 后仍是可被 systemd 读取的环境变量行。
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            RENDER.render_to_root(
                {"infer": {"http": {"listen": "0.0.0.0:8080"}}}, self.uids, "iris", root, "irisos.toml"
            )
            conf = (root / "etc/systemd/system/iris-infer.service.d/10-config.conf").read_text()
            self.assertIn("IRIS_INFER__HTTP__LISTEN=0.0.0.0:8080", conf)

    def test_default_mcp_拒绝字面凭据(self) -> None:
        # default_mcp 会烤进镜像与 drop-in，authorization/headers 一律拒绝。
        for field, value in (
            ("authorization", "Bearer sk-明文令牌"),
            ("headers", {"X-Api-Key": "sk-明文令牌"}),
        ):
            with self.subTest(field=field):
                with self.assertRaises(RENDER.ConfigError):
                    RENDER.render_env(
                        {
                            "infer": {
                                "default_mcp": [
                                    {"name": "m", "url": "http://localhost/mcp", field: value}
                                ]
                            }
                        },
                        self.uids,
                        "iris",
                    )

    def test_卡片_mcp_与_default_mcp_同规则校验(self) -> None:
        # 卡片 mcp 同样会随 IRIS_INFER__AGENTS 烤进镜像与 drop-in。
        agent = {
            "id": "iris",
            "name": "Iris",
            "mcp": [{"name": "skill", "url": "http://localhost:7000/mcp"}],
        }
        envs = RENDER.render_env({"infer": {"agents": [agent]}}, self.uids, "iris")
        self.assertEqual(
            envs["infer"]["IRIS_INFER__AGENTS"][0]["mcp"],
            [{"name": "skill", "url": "http://localhost:7000/mcp"}],
        )
        bad_variants = (
            {"authorization": "Bearer sk-明文令牌"},
            {"headers": {"X-Api-Key": "sk-明文令牌"}},
            {"command": "/bin/sh"},
        )
        for bad in bad_variants:
            with self.subTest(bad=bad):
                with self.assertRaises(RENDER.ConfigError):
                    RENDER.render_env(
                        {
                            "infer": {
                                "agents": [
                                    {
                                        "id": "iris",
                                        "name": "Iris",
                                        "mcp": [{"name": "m", "url": "http://localhost/mcp", **bad}],
                                    }
                                ]
                            }
                        },
                        self.uids,
                        "iris",
                    )
        # 既没 url 也没 socket 的条目拒绝；只有 socket 的 UDS MCP 允许。
        with self.assertRaises(RENDER.ConfigError):
            RENDER.render_env(
                {
                    "infer": {
                        "agents": [
                            {"id": "iris", "name": "Iris", "mcp": [{"name": "m"}]}
                        ]
                    }
                },
                self.uids,
                "iris",
            )
        envs = RENDER.render_env(
            {
                "infer": {
                    "agents": [
                        {
                            "id": "iris",
                            "name": "Iris",
                            "mcp": [{"name": "boxes", "socket": "/run/iris/sockets/boxes.sock"}],
                        }
                    ]
                }
            },
            self.uids,
            "iris",
        )
        self.assertEqual(
            envs["infer"]["IRIS_INFER__AGENTS"][0]["mcp"][0]["socket"],
            "/run/iris/sockets/boxes.sock",
        )

    def test_mcp_条目字段与类型对齐_mcpconfig(self) -> None:
        # infer 启动时用 McpConfig（deny_unknown_fields）反序列化这些条目；
        # 渲染器写错字段名或类型会让 infer 启动直接失败。
        def render_default_mcp(entry):
            return RENDER.render_env(
                {"infer": {"default_mcp": [entry]}}, self.uids, "iris"
            )

        good = {
            "name": "boxes",
            "transport": "http",
            "url": "http://localhost/tenants/iris/mcp",
            "socket": "/run/iris/sockets/boxes.sock",
            "prefix_tools": True,
            "timeout_secs": 30,
        }
        envs = render_default_mcp(good)
        self.assertEqual(envs["infer"]["IRIS_INFER__DEFAULT_MCP"], [good])
        # timeout_secs = 0 / null 都不设超时，也是合法值。
        for timeout in (0, None):
            with self.subTest(timeout=timeout):
                render_default_mcp(
                    {"name": "m", "url": "http://localhost/mcp", "timeout_secs": timeout}
                )

        bad_entries = (
            # 字段名写错：prefix 不是 McpConfig 字段。
            {"name": "m", "url": "http://localhost/mcp", "prefix": True},
            # 只有 http 一种 transport。
            {"name": "m", "url": "http://localhost/mcp", "transport": "stdio"},
            # timeout_secs 是 Option<u64>：字符串与负数、bool 都不行。
            {"name": "m", "url": "http://localhost/mcp", "timeout_secs": "30"},
            {"name": "m", "url": "http://localhost/mcp", "timeout_secs": -1},
            {"name": "m", "url": "http://localhost/mcp", "timeout_secs": True},
            # prefix_tools 是 bool。
            {"name": "m", "url": "http://localhost/mcp", "prefix_tools": "true"},
            # name / url / socket 是字符串。
            {"name": 1, "url": "http://localhost/mcp"},
            {"name": "m", "url": 8080},
            {"name": "m", "socket": 1},
        )
        for bad in bad_entries:
            with self.subTest(bad=bad):
                with self.assertRaises(RENDER.ConfigError):
                    render_default_mcp(bad)

        # 卡片 mcp 共用同一份校验：未知字段同样拒绝。
        with self.assertRaises(RENDER.ConfigError):
            RENDER.render_env(
                {
                    "infer": {
                        "agents": [
                            {
                                "id": "iris",
                                "name": "Iris",
                                "mcp": [
                                    {
                                        "name": "m",
                                        "url": "http://localhost/mcp",
                                        "transport": "stdio",
                                    }
                                ],
                            }
                        ]
                    }
                },
                self.uids,
                "iris",
            )

    def test_租户_id_长度上限与_boxes_一致(self) -> None:
        # 与 crates/boxes/src/tenant.rs 的 MAX_TENANT_LEN 对齐：超长租户 id 会让
        # iris-boxes.service 启动失败。
        ok = "a" + "b" * 63
        self.assertEqual(len(ok), 64)
        envs = RENDER.render_env(
            {"boxes": {"tenants": {ok: {"uids": [1001]}}}}, self.uids, "iris"
        )
        self.assertIn(ok, envs["boxes"]["IRIS_BOXES__TENANTS"])
        too_long = "a" + "b" * 64
        self.assertEqual(len(too_long), 65)
        with self.assertRaises(RENDER.ConfigError):
            RENDER.render_env(
                {"boxes": {"tenants": {too_long: {"uids": [1001]}}}},
                self.uids,
                "iris",
            )
        # 省略 tenants 时的默认租户（主用户名）也受限。
        with self.assertRaises(RENDER.ConfigError):
            RENDER.render_env({"infer": {}}, self.uids, too_long)

    def test_带字面凭据的配置不会生成剥离副本(self) -> None:
        config = (
            "[infer]\n"
            "default_mcp = [{ name = \"m\", url = \"http://localhost/mcp\", "
            "authorization = \"Bearer sk-明文令牌\" }]\n"
        )
        with tempfile.TemporaryDirectory() as tmp:
            config_path = Path(tmp) / "irisos.toml"
            config_path.write_text(config, encoding="utf-8")
            out = Path(tmp) / "out.toml"
            result = subprocess.run(
                [
                    sys.executable,
                    str(MODULE_PATH),
                    "--config",
                    str(config_path),
                    "--strip-secrets",
                    str(out),
                ],
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertFalse(out.exists())
            self.assertNotIn("sk-明文令牌", result.stderr)

    def test_剥离密钥并可重新解析(self) -> None:
        clean = RENDER.strip_secrets(self.data)
        self.assertNotIn("api_key", clean.get("provider", {}))
        text = RENDER.dump_toml(clean)
        again = tomllib.loads(text)
        self.assertNotIn("api_key", again["provider"])
        self.assertEqual(again["boxes"]["tenants"]["iris"]["uids"], ["primary", "infer"])
        RENDER.render_env(again, self.uids, "iris")
        self.assertNotIn("sk-请替换", text)


    def test_百分号在_env_中转义(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            RENDER.render_to_root(
                {"infer": {"agents": [{"id": "iris", "name": "100%", "description": "x", "version": "1"}]}},
                self.uids,
                "iris",
                root,
                "irisos.toml",
            )
            conf = root / "etc/systemd/system/iris-infer.service.d/10-config.conf"
            self.assertIn("100%%", conf.read_text())

    def test_非法符号_uid_报错(self) -> None:
        with self.assertRaises(RENDER.ConfigError):
            RENDER._resolve_uids(["not-a-uid"], self.uids, "test")

    def test_check_模式接受示例(self) -> None:
        result = subprocess.run(
            [sys.executable, str(MODULE_PATH), "--config", str(EXAMPLE), "--check"],
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_租户_id_按_boxes_规则校验(self) -> None:
        envs = RENDER.render_env(
            {
                "boxes": {
                    "tenants": {
                        "Alice_1-x": {"uids": ["root", "breakglass"]},
                    }
                }
            },
            self.uids,
            "iris",
        )
        self.assertEqual(
            envs["boxes"]["IRIS_BOXES__TENANTS"],
            {"Alice_1-x": {"uids": [0, 1002]}},
        )
        for bad in ["", "-iris", "_iris", ".iris", "a.b", "a/b", "a b", "a\tb", "租户"]:
            with self.subTest(bad=bad):
                with self.assertRaises(RENDER.ConfigError):
                    RENDER.render_env(
                        {"boxes": {"tenants": {bad: {"uids": [1001]}}}},
                        self.uids,
                        "iris",
                    )
        # 省略 tenants 时的默认租户口也必须是合法租户 id。
        with self.assertRaises(RENDER.ConfigError):
            RENDER.render_env({"infer": {}}, self.uids, "bad user")

    def test_uid_范围与符号解析(self) -> None:
        self.assertEqual(
            RENDER._resolve_uids(
                ["root", "primary", "breakglass", "infer", 0, 4294967295],
                self.uids,
                "t",
            ),
            [0, 1001, 1002, 990, 0, 4294967295],
        )
        for bad in [-1, 4294967296, True]:
            with self.subTest(bad=bad):
                with self.assertRaises(RENDER.ConfigError):
                    RENDER._resolve_uids([bad], self.uids, "t")
        with self.assertRaises(RENDER.ConfigError):
            RENDER.render_env({}, {**self.uids, "primary": -1}, "iris")

    def test_命名_provider_名字与密钥(self) -> None:
        envs = RENDER.render_env(
            {
                "providers": {
                    "fast": {"model": "m"},
                    "my-provider_1": {"model": "n"},
                }
            },
            self.uids,
            "iris",
        )
        self.assertEqual(envs["infer"]["IRIS_INFER__PROVIDERS__FAST__MODEL"], "m")
        self.assertEqual(
            envs["infer"]["IRIS_INFER__PROVIDERS__MY-PROVIDER_1__MODEL"], "n"
        )
        for bad in ["Fast", "fast.x", "fast/x", "fast__x", "", "fast x"]:
            with self.subTest(bad=bad):
                with self.assertRaises(RENDER.ConfigError):
                    RENDER.render_env(
                        {"providers": {bad: {"model": "m"}}},
                        self.uids,
                        "iris",
                    )
        with self.assertRaises(RENDER.ConfigError):
            RENDER.render_env(
                {"providers": {"fast": {"api_key": "sk-x"}}},
                self.uids,
                "iris",
            )
        # 顶层 provider.api_key 仍允许存在（provision 用它写加密凭证），但不会进环境变量。
        envs = RENDER.render_env(
            {"provider": {"model": "m", "api_key": "sk-x"}},
            self.uids,
            "iris",
        )
        self.assertEqual(envs["infer"], {"IRIS_INFER__PROVIDER__MODEL": "m"})

    def test_命名_provider_密钥不会被静默剥离(self) -> None:
        config = '[providers.fast]\nmodel = "m"\napi_key = "sk-明文令牌"\n'
        with tempfile.TemporaryDirectory() as tmp:
            config_path = Path(tmp) / "irisos.toml"
            config_path.write_text(config, encoding="utf-8")
            out = Path(tmp) / "out.toml"
            result = subprocess.run(
                [
                    sys.executable,
                    str(MODULE_PATH),
                    "--config",
                    str(config_path),
                    "--strip-secrets",
                    str(out),
                ],
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertFalse(out.exists())
            self.assertIn("api_key", result.stderr)
            self.assertNotIn("sk-明文令牌", result.stderr)

    def test_systemd_quote_引号换行回车控制字符(self) -> None:
        self.assertEqual(RENDER._systemd_quote("a=b"), "'a=b'")
        self.assertEqual(RENDER._systemd_quote("100%"), "'100%%'")
        self.assertEqual(RENDER._systemd_quote("it's"), '"it\'s"')
        self.assertEqual(RENDER._systemd_quote('a"b\\c'), "'a\"b\\c'")
        self.assertEqual(
            RENDER._systemd_quote("it's \"q\" \\"),
            '"it\'s \\"q\\" \\\\"',
        )
        self.assertEqual(RENDER._systemd_quote("a\nb"), '"a\\nb"')
        self.assertEqual(RENDER._systemd_quote("a\rb"), '"a\\rb"')
        self.assertEqual(RENDER._systemd_quote("a\tb"), '"a\\tb"')
        self.assertEqual(RENDER._systemd_quote("a\x01b"), '"a\\x01b"')
        self.assertEqual(RENDER._systemd_quote("a\x7fb"), '"a\\x7fb"')
        # 引号里的原始控制字符一律转义，不会留在单行 Environment= 里。
        for value in ["a\rb", "a\nb", "a\x01b", "a\tb"]:
            quoted = RENDER._systemd_quote(value)
            self.assertNotIn("\r", quoted)
            self.assertNotIn("\n", quoted)
            self.assertNotIn("\x01", quoted)

    def test_控制字符在_dropin_中被转义(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            RENDER.render_to_root(
                {"infer": {"socket": "/tmp/a\rb\nc'\"\\d"}},
                self.uids,
                "iris",
                root,
                "irisos.toml",
            )
            conf = (
                root / "etc/systemd/system/iris-infer.service.d/10-config.conf"
            ).read_text(encoding="utf-8")
            self.assertNotIn("\r", conf)
            lines = conf.splitlines()
            self.assertTrue(any("IRIS_INFER__SOCKET=" in line for line in lines))
            self.assertIn("\\r", conf)
            self.assertIn("\\n", conf)

    def test_空_env_四个_dropin_都清理(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for rel in RENDER.DROPINS.values():
                path = root / rel
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text("stale", encoding="utf-8")
            profile = root / "etc/profile.d/60-iris-irish.sh"
            profile.parent.mkdir(parents=True, exist_ok=True)
            profile.write_text("stale", encoding="utf-8")
            empty_envs = {"infer": {}, "boxes": {}, "skill": {}, "khala": {}, "irish": {}}
            with mock.patch.object(RENDER, "render_env", return_value=empty_envs):
                RENDER.render_to_root({}, self.uids, "iris", root, "irisos.toml")
            for rel in RENDER.DROPINS.values():
                self.assertFalse((root / rel).exists(), rel)
            self.assertFalse(profile.exists())

    def test_渲染幂等与残留清理(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            RENDER.render_to_root(self.data, self.uids, "iris", root, "irisos.toml")
            first = {
                p.relative_to(root).as_posix(): p.read_text(encoding="utf-8")
                for p in root.rglob("*")
                if p.is_file()
            }
            RENDER.render_to_root(self.data, self.uids, "iris", root, "irisos.toml")
            second = {
                p.relative_to(root).as_posix(): p.read_text(encoding="utf-8")
                for p in root.rglob("*")
                if p.is_file()
            }
            self.assertEqual(first, second)
            # 改配置去掉 skill / khala / irish 后，旧文件被清掉；boxes 仍有默认租户。
            RENDER.render_to_root(
                {"infer": {"socket": "/tmp/infer.sock"}},
                self.uids,
                "iris",
                root,
                "irisos.toml",
            )
            self.assertFalse((root / RENDER.DROPINS["skill"]).exists())
            self.assertFalse((root / RENDER.DROPINS["khala"]).exists())
            self.assertFalse((root / "etc/profile.d/60-iris-irish.sh").exists())
            self.assertTrue((root / RENDER.DROPINS["infer"]).exists())
            self.assertTrue((root / RENDER.DROPINS["boxes"]).exists())

    def test_显式空_tenants_不注入默认(self) -> None:
        envs = RENDER.render_env({"boxes": {"tenants": {}}}, self.uids, "iris")
        self.assertEqual(envs["boxes"]["IRIS_BOXES__TENANTS"], {})

    def test_check_失败路径与不写根(self) -> None:
        cases = [
            ("not toml = [\n", "TOML"),
            ("[infer]\nnot_a_field = 1\n", "未知字段"),
            ('[boxes.tenants."a.b"]\nuids = [1]\n', "租户"),
            ("[boxes.tenants.iris]\nuids = [-1]\n", "uid"),
            ('[providers.Fast]\nmodel = "m"\n', "providers"),
            ('[providers.fast]\napi_key = "sk-x"\n', "api_key"),
        ]
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            root = base / "root"
            root.mkdir()
            for index, (text, needle) in enumerate(cases):
                with self.subTest(text=text):
                    config_path = base / f"bad-{index}.toml"
                    config_path.write_text(text, encoding="utf-8")
                    result = subprocess.run(
                        [
                            sys.executable,
                            str(MODULE_PATH),
                            "--config",
                            str(config_path),
                            "--check",
                            "--root",
                            str(root),
                        ],
                        capture_output=True,
                        text=True,
                    )
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn(needle, result.stderr)
                    self.assertNotIn("sk-x", result.stderr)
                    self.assertEqual(list(root.rglob("*")), [])
            result = subprocess.run(
                [
                    sys.executable,
                    str(MODULE_PATH),
                    "--config",
                    str(EXAMPLE),
                    "--check",
                    "--primary-uid=-1",
                ],
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("uid", result.stderr)

    def test_strip_secrets_命令行往返与幂等(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "clean.toml"
            result = subprocess.run(
                [
                    sys.executable,
                    str(MODULE_PATH),
                    "--config",
                    str(EXAMPLE),
                    "--strip-secrets",
                    str(out),
                ],
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            text = out.read_text(encoding="utf-8")
            self.assertNotIn("sk-请替换", text)
            again = tomllib.loads(text)
            self.assertNotIn("api_key", again)
            self.assertNotIn("api_key", again.get("provider", {}))
            RENDER.render_env(again, self.uids, "iris")
            out2 = Path(tmp) / "clean2.toml"
            result2 = subprocess.run(
                [
                    sys.executable,
                    str(MODULE_PATH),
                    "--config",
                    str(out),
                    "--strip-secrets",
                    str(out2),
                ],
                capture_output=True,
                text=True,
            )
            self.assertEqual(result2.returncode, 0, result2.stderr)
            self.assertEqual(text, out2.read_text(encoding="utf-8"))


if __name__ == "__main__":
    unittest.main()
