import "@/skins/a2ui/index.css";
import React from "react";
import { createComponentImplementation } from "@a2ui/react";
import { Catalog, MessageProcessor, STRICT_VALIDATION, type ComponentApi } from "@a2ui/web_core";
import {
  IRIS_COMPONENT_APIS,
  IRIS_CATALOG_INSTRUCTIONS,
  IRIS_FUNCTION_IMPLEMENTATIONS,
  IRIS_THEME_SCHEMA,
} from "./catalog.ts";
import { A2UI_CATALOG_ID, type A2uiStyle, type WorkspaceActionHandlers } from "./types.ts";
import { classifyOutboundMessage, reportOutboundDisposition } from "./actions.ts";
import { buildSkinRenderers, makeComponentRenderFn, type HandlersRef } from "./react-views.ts";

// 把 catalog 实例与 React 组件共享的 handlersRef 绑定，避免全局单例串扰多个工作区。
const catalogHandlerRefs = new WeakMap<object, HandlersRef>();

const reactCatalogCache = new Map<A2uiStyle, Catalog<ComponentApi>>();

/**
 * 返回指定二级皮肤的 React 目录：组件 schema、ID、函数与 themeSchema 与 irisPromptCatalog 完全一致，
 * 仅 React 渲染实现不同。同一 style 多次调用复用同一个 Catalog（handlersRef 由 processor 更新）。
 */
export function irisReactCatalog(style: A2uiStyle): Catalog<ComponentApi> {
  const cached = reactCatalogCache.get(style);
  if (cached) {
    return cached;
  }
  const handlersRef: HandlersRef = {};
  const views = buildSkinRenderers(style);
  const implementations = IRIS_COMPONENT_APIS.map((api) =>
    createComponentImplementation(
      api,
      makeComponentRenderFn(api.name, views[api.name], style, handlersRef) as unknown as React.FC<any>
    )
  );
  const catalog: Catalog<ComponentApi> = new Catalog<ComponentApi>(
    A2UI_CATALOG_ID,
    "1.0",
    implementations,
    [...IRIS_FUNCTION_IMPLEMENTATIONS],
    IRIS_THEME_SCHEMA,
    IRIS_CATALOG_INSTRUCTIONS
  );
  catalogHandlerRefs.set(catalog, handlersRef);
  reactCatalogCache.set(style, catalog);
  return catalog;
}

/**
 * 创建配好协议 1.0 + STRICT_VALIDATION 的 MessageProcessor，并通过 outboundListener 挂出站白名单。
 * 只把 ALLOWED_UI_ACTIONS 中的 event 交给 handlers.onAction；functionCall 与非白名单动作回调 onError 并忽略。
 */
export function createA2uiMessageProcessor(
  catalog: Catalog<ComponentApi>,
  handlers?: WorkspaceActionHandlers
): MessageProcessor {
  let handlersRef = catalogHandlerRefs.get(catalog);
  if (!handlersRef) {
    handlersRef = {};
    catalogHandlerRefs.set(catalog, handlersRef);
  }
  const boundRef = handlersRef;
  boundRef.current = handlers;

  return new MessageProcessor([catalog] as never, undefined, {
    version: "1.0",
    validationConfig: STRICT_VALIDATION,
    unifiedOutbound: true,
    outboundListener: (message: unknown) => {
      reportOutboundDisposition(classifyOutboundMessage(message), boundRef.current);
    },
  });
}

export { WorkspaceWindowContext } from "./context.ts";
export type { WorkspaceWindowContextValue } from "./context.ts";
