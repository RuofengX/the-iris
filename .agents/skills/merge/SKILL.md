---
name: merge
description: >-
  把本 Delta 线程的改动落地到 the-iris 仓库的 master 分支：提交、在 nix devShell
  里验证、快进推送 origin/master。只在用户明确要求合并或落地时调用，不用于审查、
  准备或跑检查。
argument-hint: "[可选：要合并的提交或范围]"
disable-model-invocation: true
metadata:
  delta-action: land
---

# 合并 the-iris 的改动

用户已经要求合并（点了 Merge Change，或直接说落地、合并）。不要反问要不要合并，直接按下面做到底；只有遇到本文件列的阻塞才停下并说明「改动尚未合并」及原因。

## 仓库事实

- 远端 `origin` = `https://github.com/RuofengX/the-iris.git`，目标分支 `master`，仓库是公开的，无分支保护、无 CI、无 PR 流程。
- 历史是线性提交直接推 `master`。合并方式是快进推送，不创建合并提交，不改写已有提交。
- 提交约定来自 `AGENTS.md`：中文信息、禁用 emoji、末尾带 `Model:` trailer；自研部分要在提交信息里写明「为什么不复用」和评估过哪些现成方案。
- 构建、测试、clippy 必须在 nix devShell 里跑（容器里没有 cc）。见 `flake.nix` 的 devShell 与 `README.md` 的构建命令。
- 用户本地 `~/.gitconfig` 设了 `pull.ff=only`，历史不要分叉，需要变基。

## 流程

工作区在 Delta worktree 里，当前目录就是 worktree 根。

1. **确认范围**：默认是当前 worktree 相对 `origin/master` 的全部改动（已提交 + 未提交）。如果用户指定了提交或范围，只处理那些。
2. **看清工作区**：`git fetch origin`，`git status --short`，`git log --oneline origin/master..HEAD`。有未跟踪文件或未提交修改且属于本次改动，就提交；属于无关工作的不要动，若与本次改动混在一起无法区分，停下询问。
3. **变基到最新 master**：若 `origin/master` 不是 `HEAD` 的祖先，先 `git rebase origin/master`。
   - 冲突时，若意图明确就自动解决，继续 `git rebase --continue`；意图不明就 `git rebase --abort` 并停下报告冲突文件。
4. **检查提交信息**：
   - 每条新提交都要有 `Model:` trailer（沿用用户已有提交里的值，例如 `Model: deepseek-v4.1-flash:1017`；拿不准就停下问）。
   - 没有 `Model:` trailer 的提交用 `git commit --amend` 补上；已有符合约定的信息不要改写。
   - 若改动是自研（见 `AGENTS.md` 第一条硬规则）而提交信息里没写「为什么不复用」和评估过的方案，停下向用户要这段文字，不要代写后当作已完成。
5. **验证**（在要推送的最终提交上跑，不在中途版本上跑）：
   ```sh
   nix develop --command cargo build
   nix develop --command cargo test
   nix develop --command cargo clippy --workspace --all-targets
   ```
   三条都通过才算验证通过。失败或无法运行就停下并报告，不要推送。
6. **推送**：`git push origin HEAD:master`（只允许快进；若被拒绝，回到第 2 步重新 fetch，不要强制推送）。
7. **确认结果**：`git fetch origin` 后确认 `git rev-parse HEAD` 与 `git rev-parse origin/master` 相同，且 `git status --short` 只剩与本次无关的内容。推送成功前不要汇报完成。

## 阻塞时

任何一步停下，都明确说明「改动尚未合并」、卡在哪一步、需要用户做什么。不要用跳过检查、强制推送或改写他人提交来绕过。
