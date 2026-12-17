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


if __name__ == "__main__":
    unittest.main()
