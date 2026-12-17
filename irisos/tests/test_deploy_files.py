#!/usr/bin/env python3
"""irisos 部署文件的静态回归检查（python3 -m unittest discover -s irisos/tests）。"""

from __future__ import annotations

import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
IRISOS = ROOT / "irisos"


def read(path: Path) -> str:
    return path.read_text(encoding="utf-8")


def directives(text: str) -> list[str]:
    """去掉注释与空行，只留配置指令行（便于断言未被注释的指令）。"""
    return [
        line.strip()
        for line in text.splitlines()
        if line.strip() and not line.lstrip().startswith("#")
    ]


class DeployFilesTests(unittest.TestCase):
    def test_tmpfiles_共享目录与_khala_nodes(self) -> None:
        text = read(IRISOS / "tmpfiles" / "iris.conf")
        lines = directives(text)
        self.assertIn("d /run/iris/sockets 3775 root iris-services -", lines)
        # khala-nodes 属主是首次启动才创建的主用户，不能写在镜像里的 tmpfiles。
        self.assertFalse(
            any("/run/iris/sockets/khala-nodes" in line for line in lines)
        )

    def test_provision_共享目录权限与过时注释(self) -> None:
        text = read(IRISOS / "provision.sh")
        self.assertIn("install -d -m 3775 -o root -g iris-services /run/iris/sockets", text)
        self.assertIn("chown root:iris-services /run/iris/sockets", text)
        self.assertIn("chmod 3775 /run/iris/sockets", text)
        # 已存在的目录也要修正属主；infer 的 UDS 不是按 SO_PEERCRED 认证。
        self.assertNotIn("按 SO_PEERCRED uid 认证", text)
        self.assertIn("ensure_khala_node_socket_dir", text)
        self.assertIn("ensure_primary_agents_dir", text)
        # 验收命令不依赖 curl（镜像只显式装 python3）。
        self.assertNotIn("curl ", text)
        self.assertIn("socket.AF_UNIX", text)

    def test_infer_单元加固与无未用运行目录(self) -> None:
        text = read(IRISOS / "systemd/system/iris-infer.service")
        for line in [
            "UMask=0077",
            "RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_NETLINK",
            "SystemCallFilter=@system-service",
            "ProtectClock=yes",
            "ProtectHostname=yes",
            "RestrictRealtime=yes",
            "MemoryDenyWriteExecute=yes",
            "StateDirectory=iris-infer",
            "ReadWritePaths=/run/iris/sockets",
        ]:
            self.assertIn(line, text)
        lines = directives(text)
        self.assertNotIn("RuntimeDirectory=iris-infer", lines)
        self.assertNotIn("PrivateNetwork=yes", lines)

    def test_用户单元加固与_khala_socket(self) -> None:
        for name, writable in [
            ("iris-skill.service", "ReadWritePaths=-%h/.agents -/run/iris/sockets"),
            (
                "iris-khala.service",
                "ReadWritePaths=-%h/.agents -/run/iris/sockets -/run/iris/sockets/khala-nodes",
            ),
        ]:
            with self.subTest(unit=name):
                text = read(IRISOS / "systemd/user" / name)
                lines = directives(text)
                self.assertIn("ProtectSystem=strict", lines)
                self.assertIn("NoNewPrivileges=yes", lines)
                self.assertIn(writable, lines)
                self.assertNotIn("ProtectHome=yes", lines)
        khala = read(IRISOS / "systemd/user" / "iris-khala.service")
        self.assertIn("Environment=IRIS_KHALA__SOCKET=~/.agents/khala.sock", khala)

    def test_containerfile_base_digest与_patchelf移除(self) -> None:
        text = read(IRISOS / "Containerfile")
        self.assertRegex(text, r"ARG BASE_IMAGE=quay\.io/fedora/fedora-bootc@sha256:[0-9a-f]{64}")
        self.assertIn("*@sha256:*", text)
        self.assertIn("dnf remove -y patchelf", text)
        # patchelf 不再和长期运行需要的包一起装在基础层。
        base_install = text.split("dnf -y install", 1)[1].split("&& dnf clean all", 1)[0]
        self.assertNotIn("patchelf", base_install)

    def test_自带沙箱镜像_归档与接线(self) -> None:
        # 构建期烘焙归档：Containerfile COPY 的路径必须与 build.sh 产出的一致。
        containerfile = read(IRISOS / "Containerfile")
        self.assertIn(
            "COPY dist/boxes-image.tar /usr/share/iris/boxes/sandbox-image.tar",
            containerfile,
        )
        service = read(IRISOS / "systemd" / "user" / "iris-boxes.service")
        self.assertIn(
            "Environment=IRIS_BOXES__IMAGE=quay.io/fedora/fedora-minimal:42", service
        )
        self.assertIn(
            "Environment=IRIS_BOXES__IMAGE_ARCHIVE="
            "/usr/share/iris/boxes/sandbox-image.tar",
            service,
        )
        build = read(
            ROOT / ".agents" / "skills" / "irisos-build" / "scripts" / "build.sh"
        )
        self.assertIn("boxes-image.tar", build)
        self.assertIn("IRISOS_SKIP_SANDBOX_IMAGE", build)
        self.assertIn("IRISOS_SANDBOX_IMAGE", build)
        self.assertIn("quay.io/fedora/fedora-minimal:42", build)
        self.assertRegex(build, r"sha256:[0-9a-f]{64}")
        example = read(ROOT / "irisos.example.toml")
        self.assertIn('image = "quay.io/fedora/fedora-minimal:42"', example)
        self.assertIn(
            'image_archive = "/usr/share/iris/boxes/sandbox-image.tar"', example
        )

    def test_khala_写凭据不写死进单元镜像示例(self) -> None:
        unit = read(IRISOS / "systemd/user/iris-khala.service")
        # 单元里没有启用写凭据的 Environment 行（留空等于不启用）。
        self.assertFalse(
            any("IRIS_KHALA__WRITE_TOKEN_FILE" in line for line in directives(unit))
        )
        self.assertIn("write_token_file", unit)
        # 镜像里没有任何写凭据路径/值。
        containerfile = read(IRISOS / "Containerfile")
        self.assertNotIn("WRITE_TOKEN_FILE", containerfile)
        self.assertNotIn("write_token_file", containerfile)
        # 示例只写注释化的路径，不写 token 值。
        example = read(ROOT / "irisos.example.toml")
        self.assertIn("# write_token_file = ", example)
        self.assertFalse(
            any("write_token_file" in line for line in directives(example))
        )
        # provision 从 irisos.toml 读路径；缺失时用随机数生成 0600 token，
        # 不覆盖已有文件、不打印 token 值。
        provision = read(IRISOS / "provision.sh")
        self.assertIn("ensure_khala_write_token", provision)
        self.assertIn("write_token_file", provision)
        self.assertIn("/dev/urandom", provision)
        self.assertIn("chmod 0600", provision)
        self.assertIn("mv -n", provision)
        self.assertIn("unset token", provision)
        self.assertNotIn('echo "$token"', provision)

    def test_flake_代理与工具(self) -> None:
        text = read(ROOT / "flake.nix")
        self.assertNotIn("export http_proxy=http://127.0.0.1:7890", text)
        self.assertIn("NIX_ENV_PROXY", text)
        self.assertIn("pkgs.skopeo", text)
        self.assertIn("pkgs.jq", text)


if __name__ == "__main__":
    unittest.main()
