#!/usr/bin/env python3
"""iris-app WSL 后端脚本与部署文件的静态/本地测试。

不需要 Windows、WSL、Podman 或网络：用临时 HOME 跑 iris-stack 的 configure /
render-env / connection，验证配置、密钥文件权限、env 渲染、连接信息 JSON 与
关键错误信息；同时静态检查 Containerfile 与构建脚本。
"""

from __future__ import annotations

import json
import os
import re
import shutil
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path


APP_DIR = Path(__file__).resolve().parent.parent
ROOT = APP_DIR.parent
STACK = APP_DIR / "wsl" / "iris-stack.sh"
CONTAINERFILE = APP_DIR / "wsl" / "Containerfile"
BUILD_WSL = APP_DIR / "scripts" / "build-wsl-rootfs.sh"
BUILD_WINDOWS = APP_DIR / "scripts" / "build-windows.ps1"


def mode_of(path: Path) -> int:
    return stat.S_IMODE(path.stat().st_mode)


class StackTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="iris-app-stack-"))
        self.home = self.tmp / "home"
        self.state = self.tmp / "state"
        self.run_dir = self.tmp / "run"
        self.logs = self.tmp / "logs"
        for directory in (self.home, self.run_dir, self.logs):
            directory.mkdir(parents=True, exist_ok=True)
        self.env = os.environ.copy()
        self.env.update(
            {
                "HOME": str(self.home),
                "IRIS_APP_STATE_DIR": str(self.state),
                "IRIS_APP_RUNTIME_DIR": str(self.run_dir),
                "IRIS_APP_LOG_DIR": str(self.logs),
            }
        )

    def tearDown(self) -> None:
        shutil.rmtree(self.tmp, ignore_errors=True)

    def run_stack(self, *args: str, stdin: str | None = None) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            ["bash", str(STACK), *args],
            input=stdin,
            capture_output=True,
            text=True,
            env=self.env,
            cwd=str(ROOT),
            timeout=30,
        )

    def configure(self, payload: dict) -> subprocess.CompletedProcess[str]:
        return self.run_stack("configure", stdin=json.dumps(payload))

    def render_env(self) -> subprocess.CompletedProcess[str]:
        return self.run_stack("render-env")

    def test_脚本语法(self) -> None:
        result = subprocess.run(
            ["bash", "-n", str(STACK)], capture_output=True, text=True, timeout=30
        )
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_configure_与_render_env_与_connection(self) -> None:
        result = self.configure(
            {
                "provider": {"model": "gpt-test", "base_url": "https://api.example.com/v1"},
                "api_key": "sk-test-secret",
                "tenant": "iris",
            }
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        config_path = self.state / "config.json"
        key_path = self.state / "provider.key"
        self.assertEqual(mode_of(config_path), 0o600)
        self.assertEqual(mode_of(key_path), 0o600)
        config = json.loads(config_path.read_text(encoding="utf-8"))
        self.assertEqual(config["provider"]["model"], "gpt-test")
        self.assertEqual(config["provider"]["base_url"], "https://api.example.com/v1")
        self.assertEqual(config["tenant"], "iris")
        self.assertNotIn("sk-test-secret", config_path.read_text(encoding="utf-8"))
        self.assertEqual(key_path.read_text(encoding="utf-8").strip(), "sk-test-secret")

        # 再次 configure 不带 api_key：保留已有密钥，只改模型。
        result = self.configure(
            {"provider": {"model": "gpt-test-2", "base_url": ""}, "tenant": "iris"}
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(key_path.read_text(encoding="utf-8").strip(), "sk-test-secret")
        self.assertTrue((self.state / "restart.needed").exists(), "配置变化应标记重启")

        result = self.render_env()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("changed=1", result.stdout)
        env_dir = self.state / "env"
        infer_env = (env_dir / "infer.env").read_text(encoding="utf-8")
        boxes_env = (env_dir / "boxes.env").read_text(encoding="utf-8")
        khala_env = (env_dir / "khala.env").read_text(encoding="utf-8")
        for path in (env_dir / "infer.env", env_dir / "boxes.env", env_dir / "khala.env"):
            self.assertEqual(mode_of(path), 0o600)
        self.assertIn("IRIS_INFER__HTTP__LISTEN='127.0.0.1:4720'", infer_env)
        self.assertIn("IRIS_INFER__HTTP__PUBLIC_URL='http://127.0.0.1:4720'", infer_env)
        self.assertIn("IRIS_INFER__PROVIDER__MODEL='gpt-test-2'", infer_env)
        self.assertIn(f"IRIS_INFER__PROVIDER__API_KEY_FILE='{key_path}'", infer_env)
        self.assertIn("IRIS_INFER__HTTP__BOXES__SOCKET=", infer_env)
        self.assertIn("IRIS_INFER__AGENTS='", infer_env)
        self.assertNotIn("sk-test-secret", infer_env, "API key 值不能出现在 env 文件")
        self.assertIn("IRIS_BOXES__HTTP__LISTEN='127.0.0.1:4723'", boxes_env)
        self.assertIn("IRIS_BOXES__HTTP__TENANT='iris'", boxes_env)
        self.assertIn("IRIS_BOXES__HTTP__TOKEN_FILE=", boxes_env)
        self.assertIn("IRIS_BOXES__IMAGE_ARCHIVE='/usr/share/iris/boxes/sandbox-image.tar'", boxes_env)
        # 默认 boxes 引擎：auto + 发行版里的 rootless podman.socket。
        self.assertIn("IRIS_BOXES__ENGINE='auto'", boxes_env)
        self.assertIn("IRIS_BOXES__ENGINE_ENDPOINT='unix://", boxes_env)
        self.assertIn("IRIS_KHALA__HTTP__LISTEN='127.0.0.1:4721'", khala_env)
        self.assertIn("IRIS_KHALA__HTTP__WRITE_LISTEN='127.0.0.1:4722'", khala_env)
        self.assertIn("IRIS_KHALA__HTTP__READ_TOKEN_FILE=", khala_env)
        self.assertIn("IRIS_KHALA__WRITE_TOKEN_FILE=", khala_env)

        tokens = {}
        for name in ("infer.token", "khala-read.token", "khala-write.token", "boxes.token"):
            token_file = self.state / name
            self.assertTrue(token_file.exists(), name)
            self.assertEqual(mode_of(token_file), 0o600, name)
            token = token_file.read_text(encoding="utf-8").strip()
            self.assertRegex(token, r"^[0-9a-f]{64}$", name)
            tokens[name] = token

        # 没变化时再次 render-env 应为 changed=0。
        result = self.render_env()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("changed=0", result.stdout)

        result = self.run_stack("connection")
        self.assertEqual(result.returncode, 0, result.stderr)
        connection = json.loads(result.stdout)
        self.assertEqual(connection["infer_url"], "http://127.0.0.1:4720")
        self.assertEqual(connection["infer_token"], tokens["infer.token"])
        self.assertEqual(connection["khala_read_url"], "http://127.0.0.1:4721/mcp")
        self.assertEqual(connection["khala_read_token"], tokens["khala-read.token"])
        self.assertEqual(connection["khala_write_url"], "http://127.0.0.1:4722/mcp")
        self.assertEqual(connection["khala_write_token"], tokens["khala-write.token"])
        self.assertEqual(connection["boxes_url"], "http://127.0.0.1:4723/tenants/iris/mcp")
        self.assertEqual(connection["boxes_token"], tokens["boxes.token"])
        self.assertEqual(connection["boxes_tenant"], "iris")
        self.assertNotIn("sk-test-secret", result.stdout)

    def test_没有模型时_up_给出明确错误(self) -> None:
        result = self.run_stack("up")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("模型", result.stderr)

    def test_坏_json_被拒绝(self) -> None:
        result = self.run_stack("configure", stdin="not json")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("JSON", result.stderr)

    def test_boxes_引擎配置渲染到_env(self) -> None:
        result = self.configure(
            {
                "provider": {"model": "gpt-test", "base_url": ""},
                "tenant": "iris",
                "boxes": {"engine": "docker", "endpoint": "unix:///var/run/docker.sock"},
            }
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        config = json.loads((self.state / "config.json").read_text(encoding="utf-8"))
        self.assertEqual(config["boxes"]["engine"], "docker")
        self.assertEqual(config["boxes"]["endpoint"], "unix:///var/run/docker.sock")

        result = self.render_env()
        self.assertEqual(result.returncode, 0, result.stderr)
        boxes_env = (self.state / "env" / "boxes.env").read_text(encoding="utf-8")
        self.assertIn("IRIS_BOXES__ENGINE='docker'", boxes_env)
        self.assertIn("IRIS_BOXES__ENGINE_ENDPOINT='unix:///var/run/docker.sock'", boxes_env)
        # 桌面端要管理多个沙箱：对外 HTTP 允许任意合法租户（仍由 Bearer 凭据保护）。
        self.assertIn("IRIS_BOXES__HTTP__ALLOW_ALL_TENANTS='true'", boxes_env)
        # 沙箱镜像默认与 rootfs 里的归档一致。
        self.assertIn("IRIS_BOXES__IMAGE='quay.io/fedora/fedora-minimal:42'", boxes_env)

        # boxes.image 可单独配置（WSL2 一键部署向导用 AlmaLinux 沙箱镜像）。
        result = self.configure(
            {
                "provider": {"model": "gpt-test", "base_url": ""},
                "tenant": "iris",
                "boxes": {
                    "engine": "podman",
                    "endpoint": "",
                    "image": "docker.io/library/almalinux:10-minimal",
                },
            }
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        result = self.render_env()
        self.assertEqual(result.returncode, 0, result.stderr)
        boxes_env = (self.state / "env" / "boxes.env").read_text(encoding="utf-8")
        self.assertIn(
            "IRIS_BOXES__IMAGE='docker.io/library/almalinux:10-minimal'", boxes_env
        )

        # SSH 引擎端点同样原样传给 boxes。
        result = self.configure(
            {
                "provider": {"model": "gpt-test", "base_url": ""},
                "tenant": "iris",
                "boxes": {"engine": "auto", "endpoint": "ssh://ops@build-1"},
            }
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        result = self.render_env()
        self.assertEqual(result.returncode, 0, result.stderr)
        boxes_env = (self.state / "env" / "boxes.env").read_text(encoding="utf-8")
        self.assertIn("IRIS_BOXES__ENGINE_ENDPOINT='ssh://ops@build-1'", boxes_env)

        # 改回默认（空 boxes）：恢复本地 podman 端点。
        result = self.configure(
            {"provider": {"model": "gpt-test", "base_url": ""}, "tenant": "iris"}
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        result = self.render_env()
        self.assertEqual(result.returncode, 0, result.stderr)
        boxes_env = (self.state / "env" / "boxes.env").read_text(encoding="utf-8")
        self.assertIn("IRIS_BOXES__ENGINE='auto'", boxes_env)
        self.assertIn("IRIS_BOXES__ENGINE_ENDPOINT='unix://", boxes_env)
        self.assertNotIn("docker.sock", boxes_env)


class DeployFilesTest(unittest.TestCase):
    def test_containerfile_static(self) -> None:
        text = CONTAINERFILE.read_text(encoding="utf-8")
        # 最新 AlmaLinux + podman 的 WSL2 rootfs。
        self.assertIn("almalinux:10-minimal", text)
        self.assertRegex(text, r"ARG BASE_IMAGE=.*@sha256:[0-9a-f]{64}")
        self.assertIn("microdnf install", text)
        self.assertIn("install_weak_deps=0", text)
        for package in ("podman", "shadow-utils", "python3", "diffutils", "iproute"):
            self.assertIn(package, text)
        self.assertNotIn("coreutils \\", text, "AlmaLinux minimal 只有 coreutils-single，不能再装 coreutils")
        self.assertRegex(text, r"useradd .*--uid 1000.*iris")
        self.assertIn("/etc/subuid", text)
        self.assertIn("/etc/subgid", text)
        for binary in ("infer", "boxes", "khala"):
            self.assertIn(binary, text)
        self.assertIn("iris-stack", text)
        self.assertIn("boxes-image.tar", text)
        self.assertNotIn("api_key", text.lower())

    def test_构建脚本静态(self) -> None:
        result = subprocess.run(
            ["bash", "-n", str(BUILD_WSL)], capture_output=True, text=True, timeout=30
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        stack = STACK.read_text(encoding="utf-8")
        self.assertIn("up-boxes)", stack)
        self.assertIn("cmd_up_boxes()", stack)
        self.assertIn("if uses_local_podman; then", stack)
        build = BUILD_WSL.read_text(encoding="utf-8")
        self.assertIn("cargo build --release --locked --bin infer --bin boxes --bin khala", build)
        self.assertIn("podman export", build)
        self.assertIn("iris-wsl-rootfs.tar", build)
        self.assertIn("iris-wsl-backend.tar.gz", build)
        self.assertIn("iris-wsl-backend.tar.gz", BUILD_WINDOWS.read_text(encoding="utf-8"))
        self.assertIn("build-wsl-rootfs", Path(__file__).read_text(encoding="utf-8"))
        windows = BUILD_WINDOWS.read_text(encoding="utf-8")
        self.assertIn("cargo build --release --locked", windows)
        self.assertIn("iris-app.exe", windows)
        self.assertIn("iris-wsl-rootfs.tar", windows)
        self.assertIn("1.100", windows)


if __name__ == "__main__":
    unittest.main()
