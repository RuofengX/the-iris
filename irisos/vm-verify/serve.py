#!/usr/bin/env python3
"""irisos/dist 的 HTTP 文件服务 + VM report 收集。

qemu user 网络里的验证机访问 10.0.2.2:<port>（默认 8001）下载 staging、配置、
密钥文件和 run.sh，并把验证输出 POST 回 /report 追加到 report 日志。

用法：
  python3 irisos/vm-verify/serve.py [--port 8001] [--root irisos/dist] [--report irisos/dist/report.log]

只在本地验证时运行：默认监听 0.0.0.0 让 qemu user 网络可达，dist 下有 VM 用的
API key 副本；不要在不可信网络里长期开着。
"""

from __future__ import annotations

import argparse
import http.server
import os
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
DEFAULT_ROOT = REPO_ROOT / "irisos" / "dist"
DEFAULT_PORT = int(os.environ.get("VM_SERVE_PORT", "8001"))


class Handler(http.server.BaseHTTPRequestHandler):
    root: Path
    report: Path
    serve_log: Path

    def _log(self, line: str) -> None:
        self.serve_log.parent.mkdir(parents=True, exist_ok=True)
        with open(self.serve_log, "a", encoding="utf-8") as handle:
            handle.write(line + "\n")

    def do_GET(self) -> None:  # noqa: N802
        self._log(f"GET {self.path}")
        rel = self.path.split("?", 1)[0].lstrip("/")
        target = (self.root / rel).resolve()
        try:
            target.relative_to(self.root)
        except ValueError:
            self.send_error(404)
            return
        if not target.is_file():
            self.send_error(404)
            return
        data = target.read_bytes()
        self.send_response(200)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self) -> None:  # noqa: N802
        path = self.path.split("?", 1)[0]
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length)
        self._log(f"POST {path} ({length} bytes)")
        if path != "/report":
            self.send_error(404)
            return
        self.report.parent.mkdir(parents=True, exist_ok=True)
        with open(self.report, "ab") as handle:
            handle.write(body)
            if body and not body.endswith(b"\n"):
                handle.write(b"\n")
            handle.write(b"\n=== END REPORT ===\n")
        self.send_response(200)
        self.send_header("Content-Length", "2")
        self.end_headers()
        self.wfile.write(b"ok")

    def log_message(self, *args) -> None:
        pass


def main() -> None:
    parser = argparse.ArgumentParser(description="irisOS 验证机用的 HTTP 文件服务")
    parser.add_argument(
        "--port",
        type=int,
        default=DEFAULT_PORT,
        help=f"监听端口（默认 {DEFAULT_PORT}，也可用环境变量 VM_SERVE_PORT）",
    )
    parser.add_argument(
        "--root",
        type=Path,
        default=DEFAULT_ROOT,
        help=f"静态文件根目录（默认 {DEFAULT_ROOT}）",
    )
    parser.add_argument(
        "--report",
        type=Path,
        default=None,
        help="POST /report 写入的文件（默认 <root>/report.log）",
    )
    parser.add_argument(
        "--bind",
        default="0.0.0.0",
        help="监听地址（默认 0.0.0.0，qemu user 网络 10.0.2.2 可达）",
    )
    args = parser.parse_args()

    root = args.root.resolve()
    Handler.root = root
    Handler.report = (args.report or root / "report.log").resolve()
    Handler.serve_log = root / "serve.log"

    server = http.server.ThreadingHTTPServer((args.bind, args.port), Handler)
    print(
        f"serving {root} on http://{args.bind}:{args.port}，report -> {Handler.report}",
        flush=True,
    )
    server.serve_forever()


if __name__ == "__main__":
    main()
