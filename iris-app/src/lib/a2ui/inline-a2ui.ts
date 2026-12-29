// 内联 <a2ui> Express 编译与消息改写纯逻辑：不依赖 React/DOM，不接触主工作区处理器。
import {
  A2uiRequestProcessor,
  ExpressFormatFactory,
  type AgentToRendererMessage,
} from "@a2ui/agent";
import { A2UI_CATALOG_ID, irisPromptCatalog } from "./catalog.ts";

/** 内联卡片只接受本地渲染三类消息；函数调用与删除表面一律拒绝。 */
export const INLINE_A2UI_ALLOWED_MESSAGES = [
  "createSurface",
  "updateComponents",
  "updateDataModel",
] as const;

export const INLINE_A2UI_ERROR_MAX_CHARS = 1000;

export type InlineCompileResult =
  | { ok: true; surfaceId: string; messages: AgentToRendererMessage[] }
  | { ok: false; error: string };

// 默认编译落点固定为占位 id，随后由 normalizeInlineMessages 统一改写为卡片专属 id。
// 复用同一个无状态 parser，避免每次流式重编译都重建 schema helpers。
const requestProcessor = new A2uiRequestProcessor(
  [irisPromptCatalog],
  {},
  new ExpressFormatFactory({
    surfaceId: "inline_default",
    allowedMessages: [...INLINE_A2UI_ALLOWED_MESSAGES],
  })
);

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** 卡片目标本地表面 id：永远不允许是主工作区的 `"main"`。 */
export function normalizeInlineLocalSurfaceId(localSurfaceId: string): string {
  const cleaned = localSurfaceId.trim().replace(/[^a-zA-Z0-9_-]/g, "_");
  if (!cleaned || cleaned === "main") return "inline_card";
  return cleaned.startsWith("inline_") ? cleaned : `inline_${cleaned}`;
}

/** 错误摘要截断到 1000 字以内，供非阻塞提示展开显示。 */
export function formatInlineA2uiError(err: unknown): string {
  const raw = err instanceof Error ? err.message : String(err ?? "未知错误");
  const text = raw.trim() || "未知错误";
  return text.length > INLINE_A2UI_ERROR_MAX_CHARS
    ? `${text.slice(0, INLINE_A2UI_ERROR_MAX_CHARS - 1)}…`
    : text;
}

/**
 * 把编译出的消息归一到唯一本地表面：
 * - 所有组件（来自 createSurface / updateComponents，即使模型写 `surface("main")` 或 `update=true`）
 *   合并进一条指向本地 surfaceId 的 createSurface，天然补齐缺失的 createSurface；
 * - updateDataModel 保留原顺序，但 surfaceId 全部改写为本地 id；
 * - 其余消息类型（callRendererFunction / deleteSurface 等）直接拒绝。
 */
export function normalizeInlineMessages(
  rawMessages: readonly unknown[],
  localSurfaceId: string
): AgentToRendererMessage[] | { error: string } {
  const targetId = normalizeInlineLocalSurfaceId(localSurfaceId);
  const components = new Map<string, Record<string, unknown>>();
  const dataUpdates: AgentToRendererMessage[] = [];
  let initialDataModel: Record<string, unknown> = {};

  for (const item of rawMessages) {
    if (!isRecord(item)) return { error: "内联片段包含非法消息信封" };
    const keys = Object.keys(item).filter((k) => k !== "version");
    if (keys.length !== 1) {
      return { error: "内联片段包含不支持的消息类型" };
    }
    const kind = keys[0];
    if (kind === "createSurface" && isRecord(item.createSurface)) {
      const cs = item.createSurface;
      const list = Array.isArray(cs.components) ? cs.components : [];
      for (const comp of list) {
        if (!isRecord(comp) || typeof comp.id !== "string" || !comp.id) {
          return { error: "内联片段包含缺少 id 的组件" };
        }
        components.set(comp.id, structuredClone(comp));
      }
      if (isRecord(cs.dataModel)) {
        initialDataModel = { ...initialDataModel, ...structuredClone(cs.dataModel) };
      }
    } else if (kind === "updateComponents" && isRecord(item.updateComponents)) {
      const uc = item.updateComponents;
      const list = Array.isArray(uc.components) ? uc.components : [];
      for (const comp of list) {
        if (!isRecord(comp) || typeof comp.id !== "string" || !comp.id) {
          return { error: "内联片段包含缺少 id 的组件" };
        }
        components.set(comp.id, structuredClone(comp));
      }
    } else if (kind === "updateDataModel" && isRecord(item.updateDataModel)) {
      dataUpdates.push({
        version: "1.0",
        updateDataModel: {
          ...structuredClone(item.updateDataModel),
          surfaceId: targetId,
        },
      } as unknown as AgentToRendererMessage);
    } else {
      return { error: `内联卡片不支持的消息类型：${kind}` };
    }
  }

  if (components.size === 0) {
    return { error: "片段尚未包含可渲染组件" };
  }

  const createMessage = {
    version: "1.0",
    createSurface: {
      surfaceId: targetId,
      catalogId: A2UI_CATALOG_ID,
      components: [...components.values()],
      dataModel: initialDataModel,
    },
  } as unknown as AgentToRendererMessage;

  return [createMessage, ...dataUpdates];
}

/**
 * 编译单段 `<a2ui>` 内 DSL（dsl 不含外层标签）并改写为隔离本地表面消息。
 * 同步幂等：同一 dsl 每次编译产出自洽快照，交由调用方独立的本地 MessageProcessor 应用。
 */
export function compileInlineExpress(
  dsl: string,
  localSurfaceId: string,
  options?: { isFinal?: boolean }
): InlineCompileResult {
  const targetId = normalizeInlineLocalSurfaceId(localSurfaceId);
  const isFinal = options?.isFinal ?? true;
  let raw: unknown[];
  try {
    raw = requestProcessor.parser.compile(dsl, isFinal);
  } catch (err) {
    return { ok: false, error: formatInlineA2uiError(err) };
  }
  const normalized = normalizeInlineMessages(raw, targetId);
  if ("error" in normalized) {
    return { ok: false, error: formatInlineA2uiError(normalized.error) };
  }
  return { ok: true, surfaceId: targetId, messages: normalized };
}
