// 工具三元状态（开 / 审查 / 关）的界面词汇与取值。
// 每个工具的状态就是它在策略集里的策略值；没列出的按 `*` 默认值。

import type { AppState, PolicyValue, ToolInfo } from "@/lib/types"

export const POLICY_LABELS: Record<PolicyValue, string> = {
  allow: "开",
  ask: "审查",
  off: "关",
}

export const POLICY_HINTS: Record<PolicyValue, string> = {
  allow: "直接执行，无需确认",
  ask: "执行前先询问你",
  off: "停用，不会提供给模型",
}

export const GROUP_LABELS: Record<string, string> = {
  local: "本机",
  sandbox: "沙箱",
  memory: "记忆",
  skill: "技能",
  graph: "图谱",
  card: "卡片管理",
  browser: "浏览器",
  agent: "子代理",
  settings: "设置",
  other: "其他",
}

const GROUP_ORDER = [
  "local",
  "sandbox",
  "memory",
  "skill",
  "graph",
  "agent",
  "card",
  "browser",
  "settings",
  "other",
]

/** 某个工具在一张策略表下的状态（未列出的按 `*` 默认值，默认值也没有则按 allow）。 */
export function policyForSet(
  set: Record<string, PolicyValue> | undefined,
  tool: string,
  fallback: PolicyValue = "allow"
): PolicyValue {
  return set?.[tool] ?? set?.["*"] ?? fallback
}

/** 某个工具在当前策略集下的状态（开 / 审查 / 关）。 */
export function policyFor(state: AppState, tool: string): PolicyValue {
  return policyForSet(state.policy.sets[state.policy.active], tool)
}

/** 按分组把工具列表排成「大标题 → 工具行」的顺序。 */
export function toolGroupsOf(tools: ToolInfo[]): [string, ToolInfo[]][] {
  const byGroup = new Map<string, ToolInfo[]>()
  for (const tool of tools) {
    const list = byGroup.get(tool.group) ?? []
    list.push(tool)
    byGroup.set(tool.group, list)
  }
  const ordered: [string, ToolInfo[]][] = []
  for (const group of GROUP_ORDER) {
    const list = byGroup.get(group)
    if (list) {
      ordered.push([group, list])
      byGroup.delete(group)
    }
  }
  for (const [group, list] of byGroup) {
    ordered.push([group, list])
  }
  return ordered
}

/** 按分组把工具目录排成「大标题 → 工具行」的顺序。 */
export function toolGroups(state: AppState): [string, ToolInfo[]][] {
  return toolGroupsOf(state.tools)
}
