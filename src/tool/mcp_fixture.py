"""最小 MCP stdio 服务器，只给测试用。

支持 initialize / tools/list / tools/call / ping，行分隔 JSON-RPC。
"""

import json
import sys

TOOLS = [
    {
        "name": "echo",
        "description": "回声",
        "inputSchema": {
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"],
        },
    },
    {
        "name": "fail",
        "description": "总是失败",
        "inputSchema": {"type": "object", "properties": {}},
    },
]


def reply(id_, result):
    print(json.dumps({"jsonrpc": "2.0", "id": id_, "result": result}), flush=True)


def fail(id_, code, message):
    print(
        json.dumps({"jsonrpc": "2.0", "id": id_, "error": {"code": code, "message": message}}),
        flush=True,
    )


for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    message = json.loads(line)
    method = message.get("method")
    id_ = message.get("id")

    # 通知没有 id，不回。
    if id_ is None:
        continue

    if method == "initialize":
        params = message.get("params") or {}
        reply(
            id_,
            {
                "protocolVersion": params.get("protocolVersion", "2025-06-18"),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "fixture", "version": "0.1.0"},
            },
        )
    elif method == "tools/list":
        reply(id_, {"tools": TOOLS})
    elif method == "tools/call":
        params = message.get("params") or {}
        name = params.get("name")
        arguments = params.get("arguments") or {}
        if name == "echo":
            reply(
                id_,
                {
                    "content": [{"type": "text", "text": "回声: " + str(arguments.get("text", ""))}],
                    "isError": False,
                },
            )
        elif name == "fail":
            reply(
                id_,
                {"content": [{"type": "text", "text": "故意失败"}], "isError": True},
            )
        else:
            fail(id_, -32602, "unknown tool: " + str(name))
    elif method == "ping":
        reply(id_, {})
    else:
        fail(id_, -32601, "method not found: " + str(method))
