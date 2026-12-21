// 工具三元状态（开 / 审查 / 关）的界面词汇与取值。
// 每个工具的状态就是它在当前策略集里的策略值；没列出的按 `*` 默认值。

import type { AppState, PolicyValue, ToolInfo } from "@/lib/types"

export const POLICY_LABELS: Record<PolicyValue, string> = {
  allow: "开",
  ask: "审查",
  off: "关",
}

export const POLICY_HINTS: Record<PolicyValue, string> = {
  allow: "直接执行，不打扰用户",
  ask: "每次调用弹审批卡片等用户决定",
  off: "不交给模型，模型看不到也调不到",
}

export const GROUP_LABELS: Record<string, string> = {
  local: "本机",
  sandbox: "沙箱",
  memory: "记忆",
  skill: "技能",
  graph: "图谱",
  settings: "设置",
  other: "其他",
}

const GROUP_ORDER = [
  "local",
  "sandbox",
  "memory",
  "skill",
  "graph",
  "settings",
  "other",
]

/** 某个工具在当前策略集下的状态（开 / 审查 / 关）。 */
export function policyFor(state: AppState, tool: string): PolicyValue {
  const set = state.policy.sets[state.policy.active]
  return set?.[tool] ?? set?.["*"] ?? "allow"
}

/** 按分组把工具目录排成「大标题 → 工具行」的顺序。 */
export function toolGroups(state: AppState): [string, ToolInfo[]][] {
  const byGroup = new Map<string, ToolInfo[]>()
  for (const tool of state.tools) {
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

/** 打开（不是「关」）的工具数量。 */
export function countOpen(state: AppState, tools: ToolInfo[]): number {
  return tools.filter((tool) => policyFor(state, tool.name) !== "off").length
}
