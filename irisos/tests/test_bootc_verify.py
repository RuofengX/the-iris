#!/usr/bin/env python3
"""irisos/bootc-verify bootc 真机镜像验证工具链的静态回归检查。"""

from __future__ import annotations

import re
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
BOOTC_VERIFY = ROOT / "irisos" / "bootc-verify"
SCRIPTS = [
    "to-qcow2.sh",
    "launch-qemu.sh",
    "verify.sh",
    "guest-check.sh",
    "all.sh",
]


def read(path: Path) -> str:
    return path.read_text(encoding="utf-8")


class BootcVerifyTests(unittest.TestCase):
    def test_脚本语法检查(self) -> None:
        for name in SCRIPTS:
            with self.subTest(script=name):
                result = subprocess.run(
                    ["bash", "-n", str(BOOTC_VERIFY / name)],
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
        # guest-check.sh 内嵌的 python 客户端也要能编译（镜像里不保证有 curl）。
        text = read(BOOTC_VERIFY / "guest-check.sh")
        match = re.search(r"cat > /tmp/iris-http\.py <<'PY'\n(.*?)\nPY\n", text, re.S)
        self.assertIsNotNone(match)
        with tempfile.NamedTemporaryFile("w", suffix=".py", delete=True) as tmp:
            tmp.write(match.group(1))
            tmp.flush()
            result = subprocess.run(
                ["python3", "-m", "py_compile", tmp.name],
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)

    def test_脚本不调用_libvirt_且无硬编码个人路径与密钥(self) -> None:
        for name in SCRIPTS:
            with self.subTest(script=name):
                text = read(BOOTC_VERIFY / name)
                self.assertNotRegex(text, r"\bvirsh\b")
                self.assertNotRegex(text, r"\blibvirtd\b")
                self.assertNotIn("/var/home/", text)
                self.assertNotIn(".delta/worktrees", text)
                self.assertNotIn("/home/", text)
                self.assertNotIn("~", text)
                self.assertNotRegex(text, r"sk-[A-Za-z0-9_-]{16,}")
                self.assertNotRegex(text, r"Bearer [A-Za-z0-9_-]{16,}")
        # 运行期产物不能出现在仓库里。
        for name in [
            "config.toml",
            "blueprint.toml",
            "ssh-key",
            "iris-password.txt",
            "bootc-verify.qcow2",
            "report.log",
            "serial.log",
            "qemu.pid",
        ]:
            with self.subTest(artifact=name):
                self.assertFalse((BOOTC_VERIFY / name).exists())

    def test_关键参数与产物路径(self) -> None:
        to_qcow2 = read(BOOTC_VERIFY / "to-qcow2.sh")
        for fragment in [
            "flatpak-spawn",
            "sudo -n podman",
            "quay.io/centos-bootc/bootc-image-builder:latest",
            "localhost/irisos:dev",
            "--privileged",
            "--security-opt label=type:unconfined_t",
            "/var/lib/containers/storage:/var/lib/containers/storage",
            "/run/libpod:/run/libpod",
            "--local",
            "--type qcow2",
            "--rootfs \"$ROOTFS\"",
            "--config /config.toml",
            "bootc-verify.qcow2",
            "config.toml",
            "blueprint.toml",
            "ssh-keygen -q -t ed25519",
            'groups = [\"wheel\"]',
            "[[customizations.user]]",
            "iris",
        ]:
            with self.subTest(file="to-qcow2.sh", fragment=fragment):
                self.assertIn(fragment, to_qcow2)

        launch = read(BOOTC_VERIFY / "launch-qemu.sh")
        for fragment in [
            "/usr/bin/qemu-system-x86_64",
            "SSH_PORT=${SSH_PORT:-2225}",
            "HTTP_PORT=${HTTP_PORT:-18082}",
            "DISK=${DISK:-$OUT/bootc-verify.qcow2}",
            "SERIAL_LOG=${SERIAL_LOG:-$OUT/serial.log}",
            "PIDFILE=${PIDFILE:-$OUT/qemu.pid}",
            "-enable-kvm -cpu host -smp \"$CPUS\" -m \"$MEM\"",
            "-machine q35",
            'if=virtio,format=qcow2',
            "hostfwd=tcp:127.0.0.1:${SSH_PORT}-:22,hostfwd=tcp:127.0.0.1:${HTTP_PORT}-:8080",
            "-device \"virtio-net-pci,netdev=n0,mac=$MAC\"",
            "-display none -serial \"file:$SERIAL_LOG\" -monitor none",
            "-daemonize -pidfile \"$PIDFILE\"",
            "kill -0",
        ]:
            with self.subTest(file="launch-qemu.sh", fragment=fragment):
                self.assertIn(fragment, launch)

        verify = read(BOOTC_VERIFY / "verify.sh")
        for fragment in [
            "StrictHostKeyChecking=no",
            "UserKnownHostsFile=/dev/null",
            "ConnectTimeout=5",
            "SSH_USER=${SSH_USER:-iris}",
            "@127.0.0.1",
            "report.log",
            "=== ALL DONE ===",
            "401",
            "healthz",
            "127.0.0.1:$HTTP_PORT",
            "BOOTC_API_KEY_FILE",
            "BOOTC_SSH_TIMEOUT",
            "guest-check.sh",
        ]:
            with self.subTest(file="verify.sh", fragment=fragment):
                self.assertIn(fragment, verify)

        guest = read(BOOTC_VERIFY / "guest-check.sh")
        for fragment in [
            "PROVISION_RC",
            "--api-key-file",
            "--ssh-key-file",
            "--config-file",
            "/etc/irisos/irisos.toml",
            "/run/iris/sockets",
            "3775",
            "iris-services",
            "iris-infer-http-token",
            "/usr/share/iris/boxes/sandbox-image.tar",
            "IRIS_BOXES__IMAGE_ARCHIVE",
            "IRIS_BOXES__TENANTS",
            "IRIS_INFER__HTTP__BOXES__SOCKET",
            "iris-skill.service",
            "iris-khala.service",
            "iris-boxes.service",
            "podman.socket",
            "/cards",
            "409",
            "400",
            "204",
            "agent-card",
            "irish -c",
            "sshd",
            "模型调用失败",
            "=== GUEST SUMMARY",
        ]:
            with self.subTest(file="guest-check.sh", fragment=fragment):
                self.assertIn(fragment, guest)

        all_sh = read(BOOTC_VERIFY / "all.sh")
        for fragment in [
            "to-qcow2.sh",
            "launch-qemu.sh",
            "verify.sh",
            "SKIP_TO_QCOW2",
            "SKIP_LAUNCH",
            "SKIP_VERIFY",
        ]:
            with self.subTest(file="all.sh", fragment=fragment):
                self.assertIn(fragment, all_sh)

    def test_README_提到_rootful_podman_与_qemu(self) -> None:
        readme = read(BOOTC_VERIFY / "README.md")
        for fragment in [
            "rootful podman",
            "flatpak-spawn --host sudo -n podman",
            "qemu-system-x86_64",
            "bootc-image-builder",
            "不要用 libvirt",
            "root 密码",
            "bootc-verify.qcow2",
            "config.toml",
            "blueprint.toml",
            "SSH_PORT",
            "HTTP_PORT",
            "DISK",
            "BOOTC_API_KEY_FILE",
            "report.log",
            "=== ALL DONE ===",
            "已知限制",
        ]:
            with self.subTest(fragment=fragment):
                self.assertIn(fragment, readme)


if __name__ == "__main__":
    unittest.main()
