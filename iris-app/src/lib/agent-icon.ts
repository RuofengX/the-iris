// 智能体头像图标纯逻辑：内置图标集头像（MingCute SVG）+ 可选自定义 emoji、卡片 id 校验。

export type AgentAvatarPreset = { key: string; label: string }

/** 内置头像预设：存进卡片 icon 字段的是这些短 key，界面用 MingCute 矢量图标渲染。 */
export const AGENT_AVATAR_PRESETS: AgentAvatarPreset[] = [
  { key: "bot", label: "机器人" },
  { key: "cat", label: "猫咪" },
  { key: "dog", label: "狗狗" },
  { key: "rabbit", label: "兔子" },
  { key: "bear", label: "小熊" },
  { key: "bird", label: "小鸟" },
  { key: "fish", label: "小鱼" },
  { key: "ghost", label: "幽灵" },
  { key: "sparkles", label: "星光" },
  { key: "magic", label: "魔法帽" },
  { key: "bulb", label: "灵感灯泡" },
  { key: "code", label: "代码" },
  { key: "terminal", label: "终端" },
  { key: "palette", label: "调色盘" },
  { key: "brush", label: "画笔" },
  { key: "science", label: "科学" },
  { key: "flask", label: "烧瓶" },
  { key: "rocket", label: "火箭" },
  { key: "planet", label: "星球" },
  { key: "globe", label: "地球" },
  { key: "heart", label: "爱心" },
  { key: "star", label: "星星" },
  { key: "fire", label: "火焰" },
  { key: "bolt", label: "闪电" },
  { key: "moon", label: "月亮" },
  { key: "sun", label: "太阳" },
  { key: "music", label: "音乐" },
  { key: "camera", label: "相机" },
  { key: "game", label: "游戏" },
  { key: "leaf", label: "叶子" },
  { key: "flower", label: "花朵" },
  { key: "book", label: "书本" },
  { key: "pen", label: "写作" },
  { key: "target", label: "目标" },
  { key: "gift", label: "礼物" },
]

const PRESET_KEYS = new Set(AGENT_AVATAR_PRESETS.map((p) => p.key))

export function isAvatarPresetIcon(icon?: string | null): boolean {
  return Boolean(icon && PRESET_KEYS.has(icon.trim()))
}

/** 彩色 emoji 字体栈：优先彩色 emoji，避免落到黑白线框 emoji。 */
export const EMOJI_FONT_FAMILY =
  '"Iris Noto Color Emoji", "Apple Color Emoji", "Segoe UI Emoji", "Noto Color Emoji", sans-serif'

/** 清洗头像输入：去首尾空白，最多保留 8 个 Unicode 码点（够放复杂 emoji，防止长文本撑坏网格）。 */
export function cleanAgentIcon(raw: string): string {
  return Array.from(raw.trim()).slice(0, 8).join("")
}

/** 卡片 id 规则与 infer `validate_agent_id` 对齐：小写字母、数字、连字符，首尾须为字母或数字。 */
export function isValidAgentCardId(id: string): boolean {
  return /^[a-z0-9]([a-z0-9-]*[a-z0-9])?$/.test(id.trim())
}

/** 从名称推导默认卡片 id；中文名等推不出拉丁字符时用随机后缀。 */
export function suggestAgentCardId(name: string): string {
  const slug = name
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "")
  if (slug && isValidAgentCardId(slug)) return slug.slice(0, 40).replace(/-+$/, "")
  return `agent-${Math.random().toString(36).slice(2, 8)}`
}