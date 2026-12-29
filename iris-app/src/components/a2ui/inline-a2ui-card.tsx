// 回复正文内联 <a2ui> 卡片：独立本地 MessageProcessor + RendererState 隔离渲染，白名单动作与错误降级。
import React, {
  useContext,
  useId,
  useMemo,
  useRef,
  useState,
  type ComponentProps,
} from "react";
import { A2uiSurface, createComponentImplementation } from "@a2ui/react";
import { RendererState } from "@a2ui/agent";
import { Catalog, type ComponentApi } from "@a2ui/web_core";
import {
  IRIS_COMPONENT_APIS,
  IRIS_CATALOG_INSTRUCTIONS,
  IRIS_FUNCTION_IMPLEMENTATIONS,
  IRIS_THEME_SCHEMA,
  A2UI_CATALOG_ID,
} from "@/lib/a2ui/catalog";
import { createA2uiMessageProcessor } from "@/lib/a2ui/catalog-react";
import { executeWorkspaceAction } from "@/lib/a2ui/actions";
import { WorkspaceWindowContext } from "@/lib/a2ui/context";
import {
  buildSkinRenderers,
  makeComponentRenderFn,
  type HandlersRef,
} from "@/lib/a2ui/react-views";
import { useUiMode } from "@/lib/a2ui/ui-mode-store";
import type {
  A2uiStyle,
  WorkspaceActionEvent,
  WorkspaceActionHandlers,
} from "@/lib/a2ui/types";
import {
  compileInlineExpress,
  formatInlineA2uiError,
  normalizeInlineLocalSurfaceId,
} from "@/lib/a2ui/inline-a2ui";

type A2uiSurfaceModel = ComponentProps<typeof A2uiSurface>["surface"];

type LocalSession =
  | { status: "ready"; surface: A2uiSurfaceModel; localId: string }
  | { status: "error"; error: string };

/**
 * 每张内联卡片构建专属 Catalog（实现仍来自 B 的 buildSkinRenderers / makeComponentRenderFn）。
 * 不复用 irisReactCatalog(style) 的缓存实例：其内部 handlersRef 是共享的，多张卡片同时挂载会互相覆盖回调。
 * 这里传入本卡片自己的 HandlersRef，再交给官方兼容的 createA2uiMessageProcessor 创建独立本地处理器。
 */
function buildLocalInlineCatalog(
  style: A2uiStyle,
  handlersRef: HandlersRef
): Catalog<ComponentApi> {
  const views = buildSkinRenderers(style);
  const implementations = IRIS_COMPONENT_APIS.map((api) =>
    createComponentImplementation(
      api,
      makeComponentRenderFn(api.name, views[api.name], style, handlersRef) as unknown as React.FC<any>
    )
  );
  return new Catalog<ComponentApi>(
    A2UI_CATALOG_ID,
    "1.0",
    implementations,
    [...IRIS_FUNCTION_IMPLEMENTATIONS],
    IRIS_THEME_SCHEMA,
    IRIS_CATALOG_INSTRUCTIONS
  );
}

export type InlineA2uiCardProps = {
  /** 不含外层 `<a2ui>` / `</a2ui>` 标签的 Express DSL 原文。 */
  dsl: string;
  /** 当前片段是否仍在流式生成中（未闭合标签）。 */
  streaming?: boolean;
  /** 未挂载窗口上下文时的可选发送兜底；不传则显示非阻塞提示，不乱发全局会话。 */
  onSendMessage?: (text: string) => void | Promise<void>;
};

export function InlineA2uiCard({ dsl, streaming = false, onSendMessage }: InlineA2uiCardProps) {
  const { style } = useUiMode();
  const windowContext = useContext(WorkspaceWindowContext);
  const reactId = useId();
  const localSurfaceId = useMemo(
    () => normalizeInlineLocalSurfaceId(`inline_${reactId.replace(/[^a-zA-Z0-9_-]/g, "")}`),
    [reactId]
  );

  const windowContextRef = useRef(windowContext);
  windowContextRef.current = windowContext;
  const onSendMessageRef = useRef(onSendMessage);
  onSendMessageRef.current = onSendMessage;

  const [actionNotice, setActionNotice] = useState<string | null>(null);
  const [errorOpen, setErrorOpen] = useState(false);

  const session = useMemo<LocalSession>(() => {
    const handleAction = (event: WorkspaceActionEvent) => {
      const ctx = windowContextRef.current;
      if (ctx) {
        executeWorkspaceAction(event, ctx, {
          onError: (msg) => setActionNotice(msg),
        });
        return;
      }
      // 防御场景：ChatConversation 未在 WorkspaceWindowContext.Provider 内渲染。
      if (event.name === "send_message") {
        const rawText =
          typeof event.userMessage === "string" && event.userMessage.trim().length > 0
            ? event.userMessage
            : typeof event.context?.text === "string"
              ? event.context.text
              : "";
        if (!rawText.trim() || rawText.length > 4000) {
          setActionNotice("send_message 文本为空或超过 4000 字上限");
          return;
        }
        const fallback = onSendMessageRef.current;
        if (fallback) {
          try {
            const pending = fallback(rawText);
            if (pending && typeof pending.then === "function") {
              void pending.catch((err: unknown) => {
                setActionNotice(err instanceof Error ? err.message : String(err));
              });
            }
          } catch (err) {
            setActionNotice(err instanceof Error ? err.message : String(err));
          }
          return;
        }
        setActionNotice("请从主工作区卡片发送消息");
        return;
      }
      setActionNotice("当前位置未绑定窗口上下文，请从主工作区卡片操作");
    };

    const compiled = compileInlineExpress(dsl, localSurfaceId, { isFinal: !streaming });
    if (!compiled.ok) {
      return { status: "error", error: compiled.error };
    }

    try {
      const ownHandlersRef: HandlersRef = {};
      const catalog = buildLocalInlineCatalog(style, ownHandlersRef);
      const actionHandlers: WorkspaceActionHandlers = {
        onAction: handleAction,
        onError: (msg) => setActionNotice(msg),
      };
      ownHandlersRef.current = actionHandlers;
      // 硬隔离：全新本地 mp + rs，绝不 import 或触碰主工作区 mp_workspace / rs_workspace。
      const mp = createA2uiMessageProcessor(catalog, actionHandlers);
      const rs = RendererState.of(mp);
      if (streaming) {
        rs.apply(compiled.messages);
      } else {
        rs.commit(compiled.messages);
      }
      const surface = rs.getSurface(compiled.surfaceId) ?? mp.getSurface(compiled.surfaceId);
      if (!surface) {
        return { status: "error", error: "本地卡片表面未创建" };
      }
      return {
        status: "ready",
        surface: surface as unknown as A2uiSurfaceModel,
        localId: compiled.surfaceId,
      };
    } catch (err) {
      return { status: "error", error: formatInlineA2uiError(err) };
    }
  }, [dsl, localSurfaceId, style, streaming]);

  if (session.status === "error") {
    if (streaming) {
      return (
        <div
          className="my-1 w-full rounded-[4px] border border-border/35 bg-muted/15 px-2.5 py-2"
          data-inline-a2ui-loading=""
        >
          <span className="inline-flex items-center gap-1.5 text-xs text-muted-foreground">
            <span className="size-1.5 animate-pulse rounded-full bg-primary/60" />
            正在生成界面…
          </span>
        </div>
      );
    }
    const detail = session.error.slice(0, 1000);
    return (
      <div
        role="status"
        className="my-1 w-full rounded-[4px] border border-border/40 bg-muted/20 px-2 py-1 text-xs leading-5 text-muted-foreground"
        data-inline-a2ui-error=""
      >
        <button
          type="button"
          aria-expanded={errorOpen}
          className="text-left text-xs text-muted-foreground hover:text-foreground"
          onClick={() => setErrorOpen((open) => !open)}
        >
          {errorOpen ? "界面片段未生效 · 收起原因" : "界面片段未生效 · 查看原因"}
        </button>
        {errorOpen && (
          <pre className="mt-1 max-h-32 overflow-auto whitespace-pre-wrap break-all font-mono text-[11px] leading-4 text-muted-foreground">
            {detail}
          </pre>
        )}
      </div>
    );
  }

  return (
    <div
      className={`a2ui-inline-card a2ui-skin-${style} my-1 w-full min-w-0 rounded-[4px] border border-border/50 bg-transparent px-2.5 py-2`}
      data-a2ui-style={style}
      data-inline-a2ui={session.localId}
    >
      <A2uiSurface key={session.localId} surface={session.surface} />
      {streaming && (
        <div className="mt-1 text-[11px] leading-4 text-muted-foreground/80">正在生成界面…</div>
      )}
      {actionNotice && (
        <div role="status" className="mt-1 text-[11px] leading-4 text-amber-700 dark:text-amber-300">
          {actionNotice}
        </div>
      )}
      <div className="mt-1.5 border-t border-border/30 pt-1 text-[11px] leading-4 text-muted-foreground/75">
        消息内卡片；改主工作区请用界面编辑工具
      </div>
    </div>
  );
}

export function InlineA2uiCollapsed({ count }: { count: number }) {
  return (
    <div
      className="my-1 w-fit max-w-full rounded-[4px] border border-border/35 bg-muted/20 px-2 py-1 text-xs leading-4 text-muted-foreground"
      data-inline-a2ui-collapsed={count}
    >
      A2UI 片段已收起（切到 A2UI 响应式查看）
      {count > 1 ? `（共 ${count} 段）` : ""}
    </div>
  );
}
