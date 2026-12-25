import assert from "node:assert/strict"
import test from "node:test"
import {
  AGENT_AVATAR_PRESETS,
  cleanAgentIcon,
  isValidAgentCardId,
  suggestAgentCardId,
} from "./agent-icon.ts"

test("头像图标清洗：去空白、限制码点长度", () => {
  assert.equal(cleanAgentIcon("  🦊  "), "🦊")
  assert.equal(cleanAgentIcon(""), "")
  assert.equal(Array.from(cleanAgentIcon("🦊".repeat(20))).length, 8)
  assert.ok(AGENT_AVATAR_PRESETS.length >= 30)
  for (const preset of AGENT_AVATAR_PRESETS) {
    assert.ok(preset.key.length <= 16, "预设 key 不能超过后端 icon 长度上限")
  }
})

test("卡片 id 校验与建议值符合 infer 规则", () => {
  assert.equal(isValidAgentCardId("iris"), true)
  assert.equal(isValidAgentCardId("tweet-writer"), true)
  assert.equal(isValidAgentCardId("-bad"), false)
  assert.equal(isValidAgentCardId("bad_1"), false)
  assert.equal(isValidAgentCardId("Iris"), false)
  assert.equal(suggestAgentCardId("Tweet Writer"), "tweet-writer")
  const zh = suggestAgentCardId("推文写手")
  assert.equal(isValidAgentCardId(zh), true)
  assert.match(zh, /^agent-/)
})