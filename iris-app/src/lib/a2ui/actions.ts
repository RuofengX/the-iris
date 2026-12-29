// 动作白名单与纯判定逻辑：渲染器出站与按钮点击前置校验共用，绝不执行任意工具或打开外链。
import type { WorkspaceWindowContextValue } from "./context.ts";
import type { WorkspaceActionEvent, WorkspaceActionHandlers } from "./types.ts";

export const ALLOWED_UI_ACTIONS = [
  "send_message",
  "switch_conversation",
  "open_settings",
  "open_tools",
] as const;

export type AllowedUiActionName = (typeof ALLOWED_UI_ACTIONS)[number];

export function isAllowedUiActionName(name: unknown): name is AllowedUiActionName {
  return typeof name === "string" && (ALLOWED_UI_ACTIONS as readonly string[]).includes(name);
}

function isPlainRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/**
 * 在按钮触发前检查组件原始 action（未经数据绑定求值）。
 * 返回 null 表示允许交给官方 action 闭包；返回字符串表示拒绝原因。
 */
export function checkRawActionAllowed(raw: unknown): string | null {
  if (!isPlainRecord(raw)) {
    return "按钮 action 缺失或格式非法";
  }
  if ("functionCall" in raw || "call" in raw || "@call" in raw) {
    return "已拒绝 functionCall 动作：工作区仅允许白名单 event";
  }
  const event = isPlainRecord(raw.event) ? raw.event : null;
  if (!event || !isAllowedUiActionName(event.name)) {
    const name = event && typeof event.name === "string" ? event.name : "未知";
    return `已拒绝非白名单动作事件：${name}`;
  }
  return null;
}

export type OutboundDisposition =
  | { kind: "action"; event: WorkspaceActionEvent }
  | { kind: "ignore" }
  | { kind: "reject"; message: string };

/**
 * 处理 MessageProcessor 的 outboundListener 出站信封（开启 unifiedOutbound 后 action 走这里）。
 * 只放行白名单 event，拒绝 functionCall 与函数调用出站，其余消息不转发给模型。
 */
export function classifyOutboundMessage(message: unknown): OutboundDisposition {
  if (!isPlainRecord(message)) {
    return { kind: "ignore" };
  }
  if (isPlainRecord(message.action)) {
    const action = message.action;
    if (!isAllowedUiActionName(action.name)) {
      const name = typeof action.name === "string" ? action.name : "未知";
      return { kind: "reject", message: `已拒绝非白名单动作事件：${name}` };
    }
    const context = isPlainRecord(action.context) ? action.context : undefined;
    const userMessage = typeof action.userMessage === "string" ? action.userMessage : undefined;
    return {
      kind: "action",
      event: {
        name: action.name,
        ...(context ? { context } : {}),
        ...(userMessage !== undefined ? { userMessage } : {}),
      },
    };
  }
  if ("functionCall" in message || "callAgentFunction" in message || "callFunction" in message) {
    return { kind: "reject", message: "已拒绝 functionCall 出站调用：工作区不执行任意工具" };
  }
  return { kind: "ignore" };
}

export function reportOutboundDisposition(
  disposition: OutboundDisposition,
  handlers?: WorkspaceActionHandlers
): void {
  try {
    if (disposition.kind === "action") {
      handlers?.onAction?.(disposition.event);
    } else if (disposition.kind === "reject") {
      handlers?.onError?.(disposition.message);
    }
  } catch {
    // 宿主回调异常不能反向击穿 MessageProcessor 的出站分发。
  }
}

/**
 * 按契约 12.1.5 / 12.1.6 把白名单事件落到当前窗口上下文：
 * send_message 走本窗口 sendVisibleMessage，switch_conversation 只切本窗口会话。
 * 未挂载窗口上下文时仅回调 handlers.onAction 并返回 false（不伪造执行）。
 */
export function executeWorkspaceAction(
  action: WorkspaceActionEvent,
  windowContext: WorkspaceWindowContextValue | null | undefined,
  handlers?: WorkspaceActionHandlers
): boolean {
  if (!isAllowedUiActionName(action.name)) {
    handlers?.onError?.(`已拒绝非白名单动作事件：${action.name}`);
    return false;
  }
  if (!windowContext) {
    handlers?.onAction?.(action);
    return false;
  }
  try {
    switch (action.name) {
      case "send_message": {
        const rawText =
          typeof action.userMessage === "string" && action.userMessage.trim().length > 0
            ? action.userMessage
            : typeof action.context?.text === "string"
              ? action.context.text
              : "";
        if (rawText.trim().length === 0 || rawText.length > 4000) {
          handlers?.onError?.("send_message 文本为空或超过 4000 字上限");
          return false;
        }
        const pending = windowContext.sendVisibleMessage(rawText);
        if (pending && typeof pending.then === "function") {
          void pending.catch((err: unknown) => {
            handlers?.onError?.(err instanceof Error ? err.message : String(err));
          });
        }
        return true;
      }
      case "switch_conversation": {
        const id = action.context?.conversation_id;
        if (typeof id !== "string" || id.trim().length === 0) {
          handlers?.onError?.("switch_conversation 缺少有效的 context.conversation_id");
          return false;
        }
        windowContext.switchConversation(id);
        return true;
      }
      case "open_settings":
        windowContext.openSettings();
        return true;
      case "open_tools":
        windowContext.openTools();
        return true;
    }
  } catch (err) {
    handlers?.onError?.(err instanceof Error ? err.message : String(err));
    return false;
  }
}
