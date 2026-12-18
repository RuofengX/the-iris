#!/usr/bin/env bash
# the-iris 仓库级一键门禁。任何推送前在仓库根跑一次。
#
# 用法：
#   bash scripts/verify.sh        # 完整门禁（十步按顺序全跑）
#   ./scripts/verify.sh           # 同上，已可执行
#   VERIFY_SKIP_CARGO=1 bash scripts/verify.sh
#                                 # 只跑离线部分：跳过第 1-4 步 cargo test/clippy/fmt
#
# 脚本自己切到仓库根，所以从任意目录调用都一样；里面引用的路径都相对仓库根。
# 十步按顺序执行，任一步失败立即停在该步并标出步号与退出码：
#   1. cargo test --workspace --locked
#   2. cargo clippy --workspace --all-targets --locked -- -D warnings
#   3. cargo fmt --check
#   4. cargo fmt --manifest-path iris-app/Cargo.toml --check
#   5. python3 -m unittest discover -s irisos/tests -v
#   6. python3 -m unittest discover -s iris-app/tests -v
#   7. bash -n irisos/provision.sh
#   8. bash -n iris-app/wsl/iris-stack.sh
#   9. bash -n iris-app/scripts/build-wsl-rootfs.sh
#  10. python3 irisos/render-config.py --config irisos.example.toml --check
#
# 环境变量：
#   VERIFY_SKIP_CARGO=1  跳过第 1-4 步（cargo 需要网络与 target 缓存，nix 沙箱
#                        里跑不了完整门禁时只验离线部分）。
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

# 每一步打印标题与耗时；失败时标出步号后按原退出码退出。
run_step() {
  local number="$1"
  local title="$2"
  shift 2
  printf '\n==> [%s/10] %s\n' "$number" "$title"
  local start end code
  start=$(date +%s%N)
  if "$@"; then
    end=$(date +%s%N)
    printf '<== [%s/10] 通过（%d.%03ds）\n' "$number" \
      "$(((end - start) / 1000000000))" "$(((end - start) / 1000000 % 1000))"
  else
    code=$?
    printf '\n<== [%s/10] 失败：%s（退出码 %d）\n' "$number" "$title" "$code" >&2
    exit "$code"
  fi
}

if [ "${VERIFY_SKIP_CARGO:-0}" = "1" ]; then
  printf '==> [1-4/10] cargo test / clippy / fmt：跳过（VERIFY_SKIP_CARGO=1）\n'
else
  run_step 1 "cargo test --workspace --locked" \
    cargo test --workspace --locked
  run_step 2 "cargo clippy --workspace --all-targets --locked -- -D warnings" \
    cargo clippy --workspace --all-targets --locked -- -D warnings
  run_step 3 "cargo fmt --check" \
    cargo fmt --check
  run_step 4 "cargo fmt --manifest-path iris-app/Cargo.toml --check" \
    cargo fmt --manifest-path iris-app/Cargo.toml --check
fi

run_step 5 "python3 -m unittest discover -s irisos/tests -v" \
  python3 -m unittest discover -s irisos/tests -v
run_step 6 "python3 -m unittest discover -s iris-app/tests -v" \
  python3 -m unittest discover -s iris-app/tests -v
run_step 7 "bash -n irisos/provision.sh" \
  bash -n irisos/provision.sh
run_step 8 "bash -n iris-app/wsl/iris-stack.sh" \
  bash -n iris-app/wsl/iris-stack.sh
run_step 9 "bash -n iris-app/scripts/build-wsl-rootfs.sh" \
  bash -n iris-app/scripts/build-wsl-rootfs.sh
run_step 10 "python3 irisos/render-config.py --config irisos.example.toml --check" \
  python3 irisos/render-config.py --config irisos.example.toml --check

printf '\n全部通过。\n'
