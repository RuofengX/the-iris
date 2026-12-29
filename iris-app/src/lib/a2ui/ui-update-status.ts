// 标题栏「界面更新中」胶囊的状态计算（纯函数，便于单测）。
// 解决尴尬期：模型调用了 ui_update，用户已读到模型说「改好了」，但界面还没对齐到目标 revision。
import type { UiMessage } from "../types";

export interface UiUpdatingInput {
  messages: readonly UiMessage[];
  workspaceRevision: number | null;
  controllerLoading: boolean;
  hasSurface: boolean;
  localUpdating?: boolean;
}

function readToolRevision(output: unknown): number | null {
  if (!output || typeof output !== "object") return null;
  const rev = (output as { revision?: unknown }).revision;
  return typeof rev === "number" && Number.isFinite(rev) ? rev : null;
}

export function computeUiUpdating(input: UiUpdatingInput): boolean {
  if (input.localUpdating) return true;
  // 已经有界面时因增量失败/跳号正在重拉全量快照，属于界面正在更新的对齐窗口。
  if (input.controllerLoading && input.hasSurface) return true;

  // 只检查最近一条带有 ui_update 的 assistant 消息，避免古老历史里的 revision 在 host 重启后误判。
  for (let i = input.messages.length - 1; i >= 0; i -= 1) {
    const message = input.messages[i];
    if (message.role !== "assistant") continue;
    const uiTools = message.parts.filter(
      (p): p is Extract<typeof p, { type: "tool" }> => p.type === "tool" && p.name === "ui_update"
    );
    if (uiTools.length === 0) continue;

    for (const tool of uiTools) {
      if (tool.state === "input-streaming" || tool.state === "input-available") {
        return true;
      }
    }

    // 模型正文仍在流式输出（用户已读到「改好了」，但这轮还在收尾且已经调过 ui_update）：
    // 若已有输出但未对齐 revision，或者仍处于流式收尾，维持胶囊到消息结束且 revision 对齐。
    const maxTargetRevision = uiTools.reduce<number | null>((acc, tool) => {
      if (tool.state !== "output-available") return acc;
      const rev = readToolRevision(tool.output);
      if (rev === null) return acc;
      return acc === null || rev > acc ? rev : acc;
    }, null);

    if (maxTargetRevision !== null) {
      if (input.workspaceRevision === null || input.workspaceRevision < maxTargetRevision) {
        return true;
      }
      // revision 已对齐，但模型这条回复还在流式输出中：等它说完，界面也已落定，再熄灭胶囊。
      if (message.streaming) return true;
    }

    return false;
  }

  return false;
}