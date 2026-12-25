#!/usr/bin/env bash
# the-iris 仓库级一键门禁。任何推送前在仓库根跑一次。
#
# 用法：
#   bash scripts/verify.sh        # 完整门禁（cargo test / clippy / fmt）
#   ./scripts/verify.sh           # 同上，已可执行
#   VERIFY_SKIP_CARGO=1 bash scripts/verify.sh
#                                 # 跳过 cargo 步骤，只跑离线脚本语法检查
#
# 脚本自己切到仓库根，所以从任意目录调用都一样；里面引用的路径都相对仓库根。
# 任一步失败立即停在该步并标出步号与退出码：
#   1. cargo test --workspace --locked
#   2. cargo clippy --workspace --all-targets --locked -- -D warnings
#   3. cargo fmt --check
# 说明：irisOS 已改为只保留 PRD 文档（docs/prd/irisos.md），不再包含部署代码与单测。
# 环境变量：
#   VERIFY_SKIP_CARGO=1  跳过第 1-3 步（cargo 需要网络与 target 缓存，nix 沙箱
#                        里跑不了完整门禁时只验离线部分）。
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

# 每一步打印标题与耗时；失败时标出步号后按原退出码退出。
run_step() {
  local number="$1"
  local total="$2"
  local title="$3"
  shift 3
  printf '\n==> [%s/%s] %s\n' "$number" "$total" "$title"
  local start end code
  start=$(date +%s%N)
  if "$@"; then
    end=$(date +%s%N)
    printf '<== [%s/%s] 通过（%d.%03ds）\n' "$number" "$total" \
      "$(((end - start) / 1000000000))" "$(((end - start) / 1000000 % 1000))"
  else
    code=$?
    printf '\n<== [%s/%s] 失败：%s（退出码 %d）\n' "$number" "$total" "$title" "$code" >&2
    exit "$code"
  fi
}

if [ "${VERIFY_SKIP_CARGO:-0}" = "1" ]; then
  printf '==> [cargo] test / clippy / fmt：跳过（VERIFY_SKIP_CARGO=1）\n'
  run_step "offline" "offline" "bash -n scripts/*.sh" \
    bash -n scripts/verify.sh scripts/package-appimage.sh
else
  run_step 1 3 "cargo test --workspace --locked" \
    cargo test --workspace --locked
  run_step 2 3 "cargo clippy --workspace --all-targets --locked -- -D warnings" \
    cargo clippy --workspace --all-targets --locked -- -D warnings
  run_step 3 3 "cargo fmt --check" \
    cargo fmt --check
fi

printf '\n全部通过。\n'
