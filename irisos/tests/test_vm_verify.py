#!/usr/bin/env python3
"""irisos/vm-verify 纯 qemu 验证机工具链的静态回归检查。"""

from __future__ import annotations

import importlib.util
import re
import subprocess
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
VM_VERIFY = ROOT / "irisos" / "vm-verify"
SCRIPTS = ["stage.sh", "launch.sh", "run.sh"]


def read(path: Path) -> str:
    return path.read_text(encoding="utf-8")


def load_serve_module():
    spec = importlib.util.spec_from_file_location("vm_verify_serve", VM_VERIFY / "serve.py")
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)
    return module


class VmVerifyTests(unittest.TestCase):
    def test_三个_shell_脚本语法检查(self) -> None:
        for name in SCRIPTS:
            with self.subTest(script=name):
                result = subprocess.run(
                    ["bash", "-n", str(VM_VERIFY / name)],
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(result.returncode, 0, result.stderr)

    def test_脚本不调用_virsh(self) -> None:
        for path in [
            *(VM_VERIFY / name for name in SCRIPTS),
            VM_VERIFY / "serve.py",
            VM_VERIFY / "vm" / "user-data",
        ]:
            with self.subTest(path=path.name):
                self.assertNotRegex(read(path), r"\bvirsh\b")

    def test_脚本不含硬编码密钥与个人路径(self) -> None:
        for path in VM_VERIFY.rglob("*"):
            if not path.is_file() or path.name == "README.md":
                continue
            if "__pycache__" in path.parts or path.suffix in {".pyc", ".iso", ".qcow2"}:
                continue
            with self.subTest(path=str(path.relative_to(VM_VERIFY))):
                text = read(path)
                self.assertNotIn("/var/home/", text)
                self.assertNotIn(".delta/worktrees", text)
                self.assertNotRegex(text, r"sk-[A-Za-z0-9_-]{16,}")
                self.assertNotRegex(text, r"Bearer [A-Za-z0-9_-]{16,}")

    def test_launch_默认端口与转发参数(self) -> None:
        text = read(VM_VERIFY / "launch.sh")
        for long_line in [
            "VM_SSH_PORT=${VM_SSH_PORT:-2224}",
            "VM_HTTP_PORT=${VM_HTTP_PORT:-18081}",
            "VM_SERVE_PORT=${VM_SERVE_PORT:-8001}",
            "VM_MEM=${VM_MEM:-4096}",
            "VM_CPUS=${VM_CPUS:-2}",
            "qemu-system-x86_64",
            "qemu-img",
            "-enable-kvm",
            "-cpu host",
            "-machine q35",
            "hostfwd=tcp:127.0.0.1:${VM_SSH_PORT}-:22",
            "hostfwd=tcp:127.0.0.1:${VM_HTTP_PORT}-:8080",
            "-smbios type=1,serial=ds=nocloud",
            "-display none",
            "-serial \"file:$SERIAL_LOG\"",
            "-monitor none",
            "-daemonize",
            "-pidfile \"$PIDFILE\"",
            "-volid cidata",
            "-joliet",
            "-rock",
            "-F qcow2 -b",
        ]:
            with self.subTest(fragment=long_line):
                self.assertIn(long_line, text)

    def test_stage_patchelf与打包内容(self) -> None:
        text = read(VM_VERIFY / "stage.sh")
        for fragment in [
            "cargo build --release --locked",
            "patchelf --set-interpreter",
            "--set-rpath",
            "/lib64:/usr/lib64",
            "/lib64/ld-linux-x86-64.so.2",
            "/lib64/ld-linux-aarch64.so.1",
            "uname -m",
            "iris-staging.tar.gz",
            "usr/bin",
            "usr/libexec/irisos",
            "usr/lib/systemd/system",
            "usr/lib/systemd/user",
            "usr/lib/sysusers.d",
            "usr/lib/tmpfiles.d",
            "provision.sh",
            "render-config.py",
            "iris-infer.service",
            "irish khala infer skill boxes",
            "boxes-image.tar",
            "usr/share/iris/boxes",
        ]:
            with self.subTest(fragment=fragment):
                self.assertIn(fragment, text)

    def test_serve_默认端口与_report(self) -> None:
        module = load_serve_module()
        self.assertEqual(module.DEFAULT_PORT, 8001)
        self.assertEqual(module.DEFAULT_ROOT, ROOT / "irisos" / "dist")
        text = read(VM_VERIFY / "serve.py")
        for fragment in [
            'VM_SERVE_PORT", "8001"',
            '"/report"',
            "ThreadingHTTPServer",
            "do_GET",
            "do_POST",
            "--port",
        ]:
            with self.subTest(fragment=fragment):
                self.assertIn(fragment, text)

    def test_cloud_init_seed(self) -> None:
        user_data = read(VM_VERIFY / "vm" / "user-data")
        self.assertTrue(user_data.startswith("#cloud-config"))
        self.assertIn("10.0.2.2:8001/run.sh", user_data)
        self.assertIn("/report", user_data)
        self.assertIn("POST", user_data)
        self.assertIn("bash /root/run.sh", user_data)
        meta_data = read(VM_VERIFY / "vm" / "meta-data")
        self.assertIn("instance-id: irisos-verify-@@INSTANCE_ID@@", meta_data)
        launch = read(VM_VERIFY / "launch.sh")
        self.assertIn("@@INSTANCE_ID@@", launch)
        self.assertIn("vm/user-data", launch)
        self.assertIn("vm/meta-data", launch)

    def test_run_断言项与容错规则(self) -> None:
        text = read(VM_VERIFY / "run.sh")
        for fragment in [
            "PROVISION_RC",
            "/etc/irisos/irisos.toml",
            "/run/iris/sockets",
            "3775",
            "iris-services",
            "iris-infer-http-token",
            "systemd-sysusers",
            "--ssh-key-file",
            "--config-file",
            "--api-key-file",
            "systemctl --user is-active",
            "podman.socket",
            "iris-skill.service",
            "iris-khala.service",
            "iris-boxes.service",
            "/usr/share/iris/boxes/sandbox-image.tar",
            "IRIS_BOXES__IMAGE_ARCHIVE",
            "podman load",
            "podman image exists",
            "quay.io/fedora/fedora-minimal:42",
            "/cards",
            "401",
            "409",
            "400",
            "204",
            "agent-card",
            "irish -c",
            "irish -p",
            "sshd",
            "模型调用失败",
            "info ",
            "fail ",
            "PASS:",
            "FAIL:",
            "INFO:",
            "=== ALL DONE ===",
            "|| true",
        ]:
            with self.subTest(fragment=fragment):
                self.assertIn(fragment, text)
        # 不用 set -e：单条断言失败不能中断后续项。
        self.assertNotRegex(text, r"\bset -[a-zA-Z]*e")

    def test_README_与仓库文档提到_vm_verify_和不依赖_libvirt(self) -> None:
        vm_readme = read(VM_VERIFY / "README.md")
        for fragment in [
            "不依赖 libvirt",
            "qemu-system-x86_64",
            "stage.sh",
            "serve.py",
            "launch.sh",
            "kill \"$(cat",
            "VM_SSH_PORT",
            "VM_HTTP_PORT",
            "VM_SERVE_PORT",
            "VM_API_KEY_FILE",
            "不验证",
            "bootc",
        ]:
            with self.subTest(fragment=fragment):
                self.assertIn(fragment, vm_readme)
        repo_readme = read(ROOT / "irisos" / "README.md")
        self.assertIn("vm-verify", repo_readme)
        self.assertIn("不依赖 libvirt", repo_readme)
        self.assertIn("virtqemud", repo_readme)
        self.assertIn("不要用 libvirt", repo_readme)
        guide = read(ROOT / "docs" / "guide" / "irisos.md")
        self.assertIn("vm-verify", guide)

    def test_仓库里没有运行时密钥产物(self) -> None:
        for name in ["vm-api-key.txt", "http-token.txt", "report.log", "seed.iso"]:
            with self.subTest(name=name):
                self.assertFalse((VM_VERIFY / name).exists())
                self.assertFalse((VM_VERIFY / "vm" / name).exists())


if __name__ == "__main__":
    unittest.main()
