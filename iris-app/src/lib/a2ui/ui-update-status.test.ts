import test from "node:test";
import assert from "node:assert/strict";
import { computeUiUpdating } from "./ui-update-status.ts";
import type { UiMessage } from "../types.ts";

function assistantWithTool(part: Record<string, unknown>, extra: Partial<UiMessage> = {}): UiMessage {
  return {
    id: "m1",
    role: "assistant",
    parts: [part as never],
    ...extra,
  };
}

test("ui_update 参数流式输入或等待执行期间显示界面更新中", () => {
  assert.equal(
    computeUiUpdating({
      messages: [assistantWithTool({ type: "tool", id: "t1", name: "ui_update", input: {}, state: "input-streaming" })],
      workspaceRevision: 1,
      controllerLoading: false,
      hasSurface: true,
    }),
    true
  );
  assert.equal(
    computeUiUpdating({
      messages: [assistantWithTool({ type: "tool", id: "t1", name: "ui_update", input: {}, state: "input-available" })],
      workspaceRevision: 1,
      controllerLoading: false,
      hasSurface: true,
    }),
    true
  );
});

test("模型已返回改好但前端 revision 尚未追平服务端时持续显示，追平后熄灭", () => {
  const msg = assistantWithTool(
    { type: "tool", id: "t1", name: "ui_update", input: {}, state: "output-available", output: { ok: true, revision: 5 } },
    { streaming: false }
  );
  assert.equal(
    computeUiUpdating({ messages: [msg], workspaceRevision: 4, controllerLoading: false, hasSurface: true }),
    true
  );
  assert.equal(
    computeUiUpdating({ messages: [msg], workspaceRevision: 5, controllerLoading: false, hasSurface: true }),
    false
  );
});

test("revision 已对齐但模型该条回复仍在流式收尾时显示，结束后熄灭", () => {
  const msg = assistantWithTool(
    { type: "tool", id: "t1", name: "ui_update", input: {}, state: "output-available", output: { ok: true, revision: 3 } },
    { streaming: true }
  );
  assert.equal(
    computeUiUpdating({ messages: [msg], workspaceRevision: 3, controllerLoading: false, hasSurface: true }),
    true
  );
  assert.equal(
    computeUiUpdating({
      messages: [{ ...msg, streaming: false }],
      workspaceRevision: 3,
      controllerLoading: false,
      hasSurface: true,
    }),
    false
  );
});

test("工具报错、审批中、本地提交与快照重拉各分支正确区分", () => {
  assert.equal(
    computeUiUpdating({
      messages: [assistantWithTool({ type: "tool", id: "t1", name: "ui_update", input: {}, state: "output-error", errorText: "bad" })],
      workspaceRevision: 2,
      controllerLoading: false,
      hasSurface: true,
    }),
    false
  );
  assert.equal(
    computeUiUpdating({
      messages: [assistantWithTool({ type: "tool", id: "t1", name: "ui_update", input: {}, state: "approval-requested" })],
      workspaceRevision: 2,
      controllerLoading: false,
      hasSurface: true,
    }),
    false
  );
  // 首次启动还没有界面时不闪胶囊；已有界面后重拉快照显示
  assert.equal(
    computeUiUpdating({ messages: [], workspaceRevision: null, controllerLoading: true, hasSurface: false }),
    false
  );
  assert.equal(
    computeUiUpdating({ messages: [], workspaceRevision: 1, controllerLoading: true, hasSurface: true }),
    true
  );
  assert.equal(
    computeUiUpdating({ messages: [], workspaceRevision: 1, controllerLoading: false, hasSurface: true, localUpdating: true }),
    true
  );
});
