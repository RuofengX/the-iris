---
name: merge
description: >-
  把本 Delta 线程的改动落地到 the-iris 仓库的 master 分支：提交、验证、快进推送 origin/master；
  用户要求发版时再按远端最新 tag 递增版本号、打标签推送触发 CI Release。只在用户明确要求
  合并、落地或发版时调用，不用于审查、准备或跑检查。
argument-hint: "[可选：要合并的提交、范围或发版要求]"
disable-model-invocation: true
metadata:
  delta-action: land
---

# 合并（及发版）the-iris 的改动

用户已经要求合并（点了 Merge Change、输入了 `/merge`，或直接说落地、合并、提交推送）。
不要反问要不要合并，直接按下面做到底；用户只要求「提交推送」而未要求「发版」时，推到
`master` 即可，**不要顺手打 tag 触发 Release**（只有推 tag 才会发 Release）。

## 仓库事实

- 远端 `origin` = `https://github.com/RuofengX/the-iris.git`，目标分支 `master`。Delta
  worktree 里另有 `local` 远端（指向本机源 checkout 的回链），**推送只推 `origin`，绝不推 `local`**。
- 历史保持线性，快进推 `master`，不强制推送、不改写远端已有提交。本地尚未推过的提交
  可以 rebase、amend 或压成单个提交（见第 3 步）。`~/.gitconfig` 设了 `pull.ff=only`。
- 提交约定来自 `AGENTS.md`：中文信息、禁用 emoji、末尾带 `Model:` trailer（值取当前会话
  模型名，如 `Model: k3.2-flash`）；自研部分写明「为什么不复用」与评估过的现成方案。
- **仓库有 CI**（`.github/workflows/desktop-build.yml`）：
  - 推送匹配 `v*` 或 `0.*` 的 tag（例如 `0.2.2`）→ 构建 Linux AppImage 与 Windows NSIS/MSI，
    上传 Actions Artifacts，并由 `release` job 自动创建/更新同名 GitHub Release 挂安装包。
  - 手动 `workflow_dispatch` 只出 Actions Artifacts，不建 Release。
  - 构建一次约 20–25 分钟，Linux job 会先跑 `cargo test -p iris-app --lib` 和前端 `npm ci && npm run build`。
- **网络与代理**：用户 `~/.gitconfig` 给 `https://github.com` 配了
  `http.https://github.com.proxy=http://127.0.0.1:7890`，所以 `git fetch` / `git push origin` 走代理快。
  但裸 `curl`、`git ls-remote <完整URL>` 和 `gh` 默认不走它，直连常超时：调用时加环境变量
  `HTTPS_PROXY=http://127.0.0.1:7890 HTTP_PROXY=http://127.0.0.1:7890` 并加 `timeout 25`。
  `gh` 还可能因 keyring 读取超时（`Timeout trying to log in ... (keyring)`）失败，不要卡死重试。
- **构建环境**：终端通常已由 direnv 进入 nix devShell（出现 `the-iris devShell: rustc ...` 提示
  即可直接跑 `cargo`/`npm`）；不在 devShell 里时用 `nix develop --command ...`。

## 流程

工作区在 Delta worktree 里，当前目录就是 worktree 根。

1. **确认范围**：默认是当前 worktree 相对 `origin/master` 的全部改动（已提交 + 未提交）。
   用户指定了提交、范围或明确要求「发版」时，按要求执行。
2. **看清工作区与远端真实状态**：
   - `git fetch origin --tags`（本地缓存的 `origin/master` 和本地 tag 列表可能过期，远端可能已被
     其他会话/机器推进过）。
   - `git status --short`、`git log --oneline origin/master..HEAD`、
     `git rev-list --left-right --count HEAD...origin/master`（看 ahead/behind 是否分叉）。
   - `git add -An` 先干跑预览将加入的文件，确认无临时脚本、测试数据或备份文件后再真正 `git add`。
3. **同步到最新 `origin/master`（保持快进）**：
   - 分叉时优先把本地未推送提交 `git rebase origin/master` 到最新远端上，保持线性快进。
   - 若用户只想要最终成果快速推上去、或本地历史较杂（含 merge 提交等），可以在确认工作区
     干净后，基于 `origin/master` 生成单个新提交再 `git update-ref refs/heads/master`：
     `TREE=$(git write-tree)`，`git commit-tree "$TREE" -p origin/master -m "..."`（带 `Model:` trailer）。
     这是压缩**未推送**的本地提交，不改写远端历史，推送仍走普通快进。
   - 冲突时，若两边是各自插入的独立代码块（import、state、JSX 区块等），两边都保留并手工对齐
     括号闭合；同一模块的重复 `import { ... } from "..."` 要合并成一行去重。意图不明就中止并报告。
4. **检查提交信息**：新提交都要有 `Model:` trailer（当前模型名）；缺 trailer 的本地未推提交用
   `git commit --amend` 或 `rebase` 补上。自研部分缺「为什么不复用」说明时，先按代码事实补齐说明。
5. **验证**（在要推送的最终提交上跑，不只看管道末尾输出）：
   - 注意：命令后接 `| tail` 会掩盖测试退出码。用 `set -o pipefail` 或把输出重定向到日志文件后
     `echo "EXIT=$?"` 检查退出码。
   - 后端（按改动范围跑，涉及桌面宿主至少跑）：
     ```sh
     cargo test -p iris-app --lib --locked
     cargo test -p iris-app --bin iris-app --locked   # 有 bin 单测（如导航守卫）时
     ```
     改动 `Cargo.toml` 版本或依赖后 `Cargo.lock` 需先不带 `--locked` 刷新（可用
     `cargo test -p iris-app --lib --offline` 离线写回），刷新后再带 `--locked` 验证。
   - 前端改动时在 `iris-app/` 跑：`npm run typecheck`、`npm test`、`npm run build`（A2UI 契约或
     提示词改动还要跑 `npm run a2ui:export` 并确认生成的 md/json 已一并提交，否则 `include_str!` 会编译失败）。
   - 全量兜底（涉及跨 crate 改动或时间充裕时）：`cargo test`、`cargo clippy --workspace --all-targets`。
   - `irisos/render-config.py` 或 `irisos/tests/` 改动时加跑
     `python3 -m unittest discover -s irisos/tests`。
   - 验证失败就停下报告，不要推送。合并冲突刚解决完时必须至少重跑 typecheck 和相关测试。
   - **进程清理纪律**：测试用的桌面实例放在独立 tmux 会话里，清理时用精确 PID 或
     `tmux kill-session -t <会话名>`；**严禁裸 `pkill -x iris-app`**（会误杀用户桌面上正在看的
     实例）和**严禁 `pkill -f <任意字符串>`**（会匹配当前 shell 自身命令行把脚本杀掉）。
6. **GitHub `workflow` scope 检查（本仓库常见拒绝原因）**：
   - 当前 gh/git 凭证是 OAuth App token，可能**没有 `workflow` scope**。只要推送的新增提交里有
     任何 commit 改了 `.github/workflows/*`，GitHub 就会拒绝：
     `refusing to allow an OAuth App to create or update workflow ... without workflow scope`。
   - 推送前检查：`git diff --name-only origin/master HEAD -- .github/workflows/`。
   - 若不为空且用户**没有要求改 CI**：把 workflow 改动从本次推送剔除（如
     `git checkout origin/master -- .github/workflows/` 后整理提交；本地中间 commit 仍含改动时
     用第 3 步的单提交方式压平，确保相对 `origin/master` 的 workflow diff 为空），并告诉用户这部分未推。
   - 若用户**明确要求改 CI workflow**：用官方命令一劳永逸补上 scope——在 tmux 里带代理运行
     `tmux new-session -d -s gh-wf -e HTTPS_PROXY=http://127.0.0.1:7890 -e HTTP_PROXY=http://127.0.0.1:7890 "gh auth refresh -h github.com -s workflow; sleep 3600"`
     （不带管道 `tee`、给足 keyring 读取时间），capture-pane 取出一次性授权码交给用户在浏览器确认；
     gh 会自动换取新 token 并写回原 keyring，此后 `gh auth git-credential` 自动生效，推送不再被拒。
7. **推送前核对远端与分支保护**（尽量用带代理与超时的只读命令；gh 失败不阻塞基本核对）：
   - `git remote get-url origin` 确认是 `https://github.com/RuofengX/the-iris.git`。
   - 可选核对默认分支/保护规则（加代理与 timeout）：
     `HTTPS_PROXY=http://127.0.0.1:7890 timeout 20 gh api repos/RuofengX/the-iris --jq .defaultBranchRef.name`。
   - 若远端明确要求 PR/评审或状态检查才能合入（不再允许直推），停下说明，不要绕过。
8. **推送 master**：`git push origin HEAD:master`（只允许快进；被拒为非快进时回第 2 步重新 fetch
   整合，不要 `--force`）。推完 `git fetch origin` 核对 `HEAD` 与 `origin/master` 一致。
9. **可选：发版（仅用户明确要求发版/打版本时）**：
   - 查远端最新已发 tag（不能只看本地 tag 或 `Cargo.toml` 当前版本，当前版本可能已发过）：
     `git ls-remote --tags origin` 或 fetch 后 `git tag --sort=-version:refname | head`。
   - 选一个比已发版本新的版本号（例如最新 `0.2.1` → `0.2.2`，tag 命名沿用远端数字风格如 `0.2.2`）。
   - 同步 bump：`Cargo.toml` 的 `[workspace.package]` version 和 `crates/desktop/tauri.conf.json`
     的 `version`，跑 `cargo test -p iris-app --lib --offline` 或 `cargo check --offline` 刷新 `Cargo.lock`
     里 workspace 各包版本，确认无残留旧版本后单独提交版本 bump 并推送 `master`。
   - 打 tag 并推 tag：`git tag <版本> <提交>`、`git push origin <版本>`。tag 里不能包含未获准推送的
     `.github/workflows/*` 改动（检查同上），否则 tag 推送也会被 scope 拒绝。
   - 确认 CI 已触发即可汇报，不要前台长时间轮询等构建（约 20+ 分钟）：
     `HTTPS_PROXY=http://127.0.0.1:7890 timeout 25 gh run list --repo RuofengX/the-iris --workflow desktop-build.yml --limit 3`
     确认对应 tag 的 run 为 `in_progress`（把 run 链接给用户；Release 会在构建成功后自动创建挂包）。
10. **可选：清理 `target`**（仅用户要求时）：`target` 往往占十几到几十 GB，用 `rm -rf target` 或
    `cargo clean` 清理。必须在所有 cargo 验证完成后最后做；Linux 下删除 `target/debug/iris-app`
    不影响正在运行的桌面预览进程（内存已映射），但该窗口关闭后需重新 `cargo build` 才能再启动。

## 阻塞时

任何一步停下，都明确说明「改动尚未合并/发版」、卡在哪一步、需要用户做什么。不要用跳过检
查、强制推送或改写远端提交来绕过。
