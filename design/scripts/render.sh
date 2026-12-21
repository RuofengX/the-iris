#!/usr/bin/env bash
# 把 src/iris-chat.jsx 渲染进 iris-chat.fig（替换当前页面上的画板）。
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

OP=./node_modules/.bin/openpencil
FIG=iris-chat.fig
JSX=src/iris-chat.jsx

if [ ! -f "$FIG" ]; then
  npx openpencil eval >/dev/null 2>&1 || true
  echo "先创建 $FIG：用 openpencil import 一个空 HTML，或直接把已有 .fig 放进来。" >&2
  exit 1
fi

# 清掉旧画板再渲染，避免重复。
"$OP" eval "$FIG" -c "figma.currentPage.children.forEach(n => n.remove()); return 0" -w >/dev/null
python3 - "$JSX" <<'PY' > /tmp/iris-chat-args.json
import json, sys
print(json.dumps({"jsx": open(sys.argv[1]).read()}))
PY
"$OP" tool call render "$FIG" --args-file /tmp/iris-chat-args.json -w
echo "已渲染 $JSX → $FIG"
