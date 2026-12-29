// 超集组件的 React 渲染实现：复用本地 shadcn/Radix 原语、MingCute 本地图标与本地 SVG 趋势图。
// 所有视觉 token 由 skins/a2ui 下的 .a2ui-skin-<id> CSS 变量与作用域规则提供，组件 props 不接受样式注入。
import React from "react";
import type { ComponentContext } from "@a2ui/web_core";
import {
  Group,
  Panel,
  Separator as PanelSeparator,
  type GroupImperativeHandle,
} from "react-resizable-panels";
import {
  AlertTriangleIcon,
  ArrowDownIcon,
  ArrowUpIcon,
  CheckIcon,
  ClockIcon,
  Loader2Icon,
} from "@/components/icons";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Textarea } from "@/components/ui/textarea";
import { Label } from "@/components/ui/label";
import { Checkbox } from "@/components/ui/checkbox";
import { Switch } from "@/components/ui/switch";
import { Separator } from "@/components/ui/separator";
import { Badge as UiBadge } from "@/components/ui/badge";
import {
  Card,
  CardContent,
  CardHeader,
  CardTitle,
} from "@/components/ui/card";
import {
  Tabs,
  TabsContent,
  TabsList,
  TabsTrigger,
} from "@/components/ui/tabs";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { WorkspaceWindowContext } from "./context.ts";
import type { WorkspaceActionHandlers } from "./types.ts";
import { checkRawActionAllowed } from "./actions.ts";
import {
  computeTrendGeometry,
  normalizeSplitSizes,
  sizesToLayout,
  splitDataPath,
} from "./trend.ts";

const h = React.createElement;

type BuildChild = (id: string, basePath?: string) => React.ReactNode;

export interface HandlersRef {
  current?: WorkspaceActionHandlers;
}

interface RenderArgs {
  props: Record<string, any>;
  buildChild: BuildChild;
  context: ComponentContext;
}

type ViewFn = (args: RenderArgs) => React.ReactNode;

function weightStyle(props: Record<string, any>): React.CSSProperties | undefined {
  // flexBasis 必须为 0：weight 语义是按比例分配剩余空间，不能用内容尺寸（auto）作基准，
  // 否则长消息会把所在列的宽度/高度撑大，把相邻栏或输入框挤出画布。
  return typeof props.weight === "number" && Number.isFinite(props.weight)
    ? { flexGrow: props.weight, flexShrink: 1, flexBasis: 0, minWidth: 0, minHeight: 0 }
    : undefined;
}

function childRefParts(ref: unknown, fallbackBasePath?: string): { id: string; basePath?: string } | null {
  if (typeof ref === "string" && ref.length > 0) {
    return { id: ref, ...(fallbackBasePath !== undefined ? { basePath: fallbackBasePath } : {}) };
  }
  if (ref && typeof ref === "object" && typeof (ref as { id?: unknown }).id === "string") {
    const obj = ref as { id: string; basePath?: unknown };
    const bp = typeof obj.basePath === "string" ? obj.basePath : fallbackBasePath;
    return { id: obj.id, ...(bp !== undefined ? { basePath: bp } : {}) };
  }
  return null;
}

function renderRef(
  buildChild: BuildChild,
  ref: unknown,
  key: React.Key,
  fallbackBasePath?: string
): React.ReactNode {
  const parts = childRefParts(ref, fallbackBasePath);
  if (!parts) {
    return null;
  }
  return h(React.Fragment, { key }, buildChild(parts.id, parts.basePath));
}

function renderList(buildChild: BuildChild, list: unknown, fallbackBasePath?: string): React.ReactNode[] {
  if (!Array.isArray(list)) {
    return [];
  }
  const out: React.ReactNode[] = [];
  list.forEach((item, i) => {
    const node = renderRef(buildChild, item, i, fallbackBasePath);
    if (node !== null) out.push(node);
  });
  return out;
}

function asString(value: unknown, fallback = ""): string {
  if (typeof value === "string") return value;
  if (value === null || value === undefined) return fallback;
  if (typeof value === "number" || typeof value === "boolean") return String(value);
  return fallback;
}

function useDataPathValue(context: ComponentContext, path: string, enabled: boolean): unknown {
  const [value, setValue] = React.useState<unknown>(undefined);
  React.useEffect(() => {
    if (!enabled) return undefined;
    const sub = context.dataContext.subscribeDynamicValue<unknown>(
      { "@path": path },
      (next) => setValue(next)
    );
    setValue(sub.value);
    return () => sub.unsubscribe();
  }, [context, path, enabled]);
  return value;
}

function withWeight(element: React.ReactElement, props: Record<string, any>): React.ReactElement {
  const style = weightStyle(props);
  if (!style) return element;
  const prev = (element.props as { style?: React.CSSProperties }).style;
  return React.cloneElement(element as React.ReactElement<{ style?: React.CSSProperties }>, {
    style: { ...prev, ...style },
  });
}

function buildRowLike(direction: "row" | "column") {
  return ({ props, buildChild, context }: RenderArgs): React.ReactNode => {
    const justifyMap: Record<string, string> = {
      start: "flex-start",
      center: "center",
      end: "flex-end",
      spaceBetween: "space-between",
      spaceAround: "space-around",
      spaceEvenly: "space-evenly",
      stretch: "stretch",
    };
    const alignMap: Record<string, string> = {
      start: "flex-start",
      center: "center",
      end: "flex-end",
      stretch: "stretch",
    };
    const justify = justifyMap[props.justify as string] ?? "flex-start";
    const align = alignMap[props.align as string] ?? "stretch";
    return h(
      "div",
      {
        className: `a2ui-box a2ui-${direction}`,
        style: {
          ...weightStyle(props),
          justifyContent: justify,
          alignItems: align,
          ...(direction === "column" && props.justify === "stretch" ? { flexGrow: props.weight ?? 1 } : {}),
        },
        "data-justify": props.justify,
      },
      renderList(buildChild, props.children, context.dataContext.path)
    );
  };
}

function renderListBox({ props, buildChild, context }: RenderArgs): React.ReactNode {
  const horizontal = props.direction === "horizontal";
  return h(
    "div",
    {
      className: `a2ui-box a2ui-list a2ui-list-${horizontal ? "horizontal" : "vertical"}`,
      style: weightStyle(props),
      role: "list",
    },
    renderList(buildChild, props.children, context.dataContext.path)
  );
}

function renderCard({ props, buildChild, context }: RenderArgs): React.ReactNode {
  const basePath = context.dataContext.path;
  return h(
    Card,
    { className: "a2ui-card", style: weightStyle(props) },
    props.title !== undefined && props.title !== null && props.title !== ""
      ? h(
          CardHeader,
          { className: "a2ui-card-header" },
          h(CardTitle, { className: "a2ui-card-title" }, asString(props.title))
        )
      : null,
    h(
      CardContent,
      { className: "a2ui-card-content" },
      renderRef(buildChild, props.child, "card-child", basePath)
    )
  );
}

function renderText({ props }: RenderArgs): React.ReactNode {
  const variant = props.variant === "caption" || props.variant === "title" ? props.variant : "body";
  return h(
    "span",
    {
      className: `a2ui-text a2ui-text-${variant}`,
      "data-variant": variant,
      style: weightStyle(props),
    },
    asString(props.text)
  );
}

function renderButton(handlersRef: HandlersRef) {
  return ({ props, buildChild, context }: RenderArgs): React.ReactNode => {
    const variant = props.variant === "primary" || props.variant === "borderless" ? props.variant : "default";
    // 统一用 ghost 变体：避开宿主皮肤对 `.iris-primary` 的全局 !important 覆盖，
    // 按钮外观完全由 A2UI 皮肤作用域下的 `.a2ui-btn` / `.a2ui-btn-*` 规则决定。
    const uiVariant = "ghost";
    const onClick = () => {
      const raw = (context.componentModel as { properties?: Record<string, unknown> }).properties?.action;
      const reason = checkRawActionAllowed(raw);
      if (reason !== null) {
        handlersRef.current?.onError?.(reason);
        return;
      }
      const run = (props as { action?: () => Promise<void> }).action;
      if (typeof run === "function") {
        void run().catch((err: unknown) => {
          handlersRef.current?.onError?.(err instanceof Error ? err.message : String(err));
        });
      }
    };
    return h(
      "div",
      { className: "a2ui-button-wrap", style: weightStyle(props) },
      h(
        Button,
        {
          type: "button",
          variant: uiVariant,
          className: `a2ui-btn a2ui-btn-${variant}`,
        onClick,
        },
        renderRef(buildChild, props.child, "btn-child", context.dataContext.path)
      )
    );
  };
}

function renderTextField({ props, context }: RenderArgs): React.ReactNode {
  const id = `a2ui-tf-${context.componentModel.id}`;
  const variant = typeof props.variant === "string" ? props.variant : "shortText";
  const common = {
    id,
    className: "a2ui-input",
    value: asString(props.value),
    placeholder: props.placeholder !== undefined ? asString(props.placeholder) : undefined,
    "aria-invalid": props.isValid === false ? true : undefined,
    onChange: (e: React.ChangeEvent<HTMLInputElement | HTMLTextAreaElement>) => {
      const setVal = (props as { setValue?: (v: string) => void }).setValue;
      setVal?.(e.target.value);
    },
  };
  return h(
    "div",
    { className: "a2ui-field", style: weightStyle(props) },
    h(Label, { htmlFor: id, className: "a2ui-label" }, asString(props.label)),
    variant === "longText"
      ? h(Textarea, { ...common, rows: 4, className: "a2ui-input a2ui-textarea" })
      : h(Input, {
          ...common,
          type: variant === "number" ? "number" : variant === "obscured" ? "password" : "text",
        }),
    Array.isArray(props.validationErrors) && props.validationErrors.length > 0
      ? h("div", { className: "a2ui-field-error", role: "alert" }, props.validationErrors.join("；"))
      : null
  );
}

function renderCheckBox({ props, context }: RenderArgs): React.ReactNode {
  const id = `a2ui-cb-${context.componentModel.id}`;
  return h(
    "div",
    { className: "a2ui-check-row", style: weightStyle(props) },
    h(Checkbox, {
      id,
      checked: Boolean(props.value),
      onCheckedChange: (checked) => {
        (props as { setValue?: (v: boolean) => void }).setValue?.(checked === true);
      },
      "aria-invalid": props.isValid === false ? true : undefined,
    }),
    h(Label, { htmlFor: id, className: "a2ui-label a2ui-inline-label" }, asString(props.label))
  );
}

function renderSwitch({ props, context }: RenderArgs): React.ReactNode {
  const id = `a2ui-sw-${context.componentModel.id}`;
  return h(
    "div",
    { className: "a2ui-switch-row", style: weightStyle(props) },
    props.label !== undefined && props.label !== null
      ? h(Label, { htmlFor: id, className: "a2ui-label a2ui-inline-label" }, asString(props.label))
      : null,
    h(Switch, {
      id,
      checked: Boolean(props.value),
      onCheckedChange: (checked) => {
        (props as { setValue?: (v: boolean) => void }).setValue?.(checked);
      },
      className: "a2ui-switch",
    })
  );
}

function renderChoicePicker(style: string) {
  return ({ props, context }: RenderArgs): React.ReactNode => {
  const id = `a2ui-cp-${context.componentModel.id}`;
  const options = Array.isArray(props.options)
    ? (props.options as Array<{ label?: unknown; value?: unknown }>)
    : [];
  const selected = Array.isArray(props.value) ? (props.value as string[]) : [];
  const multiple = props.variant === "multipleSelection";
  const currentValue = selected[0] ?? "";
  const setValue = (props as { setValue?: (v: string[]) => void }).setValue;
  return h(
    "div",
    { className: `a2ui-skin-${style} a2ui-field a2ui-choice-field`, style: weightStyle(props) },
    props.label !== undefined && props.label !== null
      ? h(Label, { htmlFor: id, className: "a2ui-label" }, asString(props.label))
      : null,
    h(
      Select,
      {
        value: currentValue || undefined,
        onValueChange: (next: string) => {
          if (multiple) {
            const exists = selected.includes(next);
            setValue?.(exists ? selected.filter((v) => v !== next) : [...selected, next]);
          } else {
            setValue?.([next]);
          }
        },
      },
      h(
        SelectTrigger,
        { id, className: "a2ui-select-trigger", "aria-label": props.label !== undefined ? asString(props.label) : "选择" },
        h(SelectValue, {
          placeholder: multiple && selected.length > 1 ? `已选 ${selected.length} 项` : "请选择",
        })
      ),
      h(
        SelectContent,
        { className: `a2ui-skin-${style} a2ui-select-content` },
        options.map((opt, i) =>
          h(
            SelectItem,
            { key: `${asString(opt.value)}-${i}`, value: asString(opt.value), className: "a2ui-select-item" },
            asString(opt.label, asString(opt.value))
          )
        )
      )
    )
  );
  };
}

function renderDivider({ props }: RenderArgs): React.ReactNode {
  const vertical = props.axis === "vertical";
  return h(Separator, {
    orientation: vertical ? "vertical" : "horizontal",
    className: `a2ui-divider ${vertical ? "a2ui-divider-v" : "a2ui-divider-h"}`,
    style: weightStyle(props),
  });
}

function renderTabs({ props, buildChild, context }: RenderArgs): React.ReactNode {
  const tabs = Array.isArray(props.tabs) ? (props.tabs as Array<{ title?: unknown; child?: unknown }>) : [];
  const [active, setActive] = React.useState("0");
  const safeIndex = Math.min(Number(active) || 0, Math.max(0, tabs.length - 1));
  if (tabs.length === 0) {
    return h("div", { className: "a2ui-tabs-empty" }, "暂无标签页");
  }
  return h(
    Tabs,
    {
      value: String(safeIndex),
      onValueChange: setActive,
      className: "a2ui-tabs",
      style: weightStyle(props),
    },
    h(
      TabsList,
      { className: "a2ui-tabs-list" },
      tabs.map((tab, index) =>
        h(TabsTrigger, { key: index, value: String(index), className: "a2ui-tab-trigger" }, asString(tab.title))
      )
    ),
    tabs.map((tab, index) =>
      h(
        TabsContent,
        { key: index, value: String(index), className: "a2ui-tab-content" },
        renderRef(buildChild, tab.child, `tab-${index}`, context.dataContext.path)
      )
    )
  );
}

function SplitView({ props, buildChild, context }: RenderArgs): React.ReactNode {
  const childRefs: unknown[] = Array.isArray(props.children) ? (props.children as unknown[]) : [];
  const count = Math.max(1, childRefs.length);
  const componentId = context.componentModel.id;
  const dataPath = splitDataPath(componentId);
  const propSizes = Array.isArray(props.sizes) ? props.sizes : undefined;
  const storedSizes = useDataPathValue(context, dataPath, propSizes === undefined);

  const wrapRef = React.useRef<HTMLDivElement | null>(null);
  const groupRef = React.useRef<GroupImperativeHandle | null>(null);
  const timerRef = React.useRef<ReturnType<typeof setTimeout> | null>(null);
  const lastAppliedRef = React.useRef<string>("");

  const [narrow, setNarrow] = React.useState(false);
  React.useEffect(() => {
    const el = wrapRef.current;
    if (!el || typeof ResizeObserver === "undefined") return undefined;
    const observer = new ResizeObserver((entries) => {
      for (const entry of entries) {
        const width = entry.contentRect.width;
        if (width > 0) setNarrow(width < 760);
      }
    });
    observer.observe(el);
    return () => observer.disconnect();
  }, []);

  React.useEffect(() => {
    return () => {
      if (timerRef.current) clearTimeout(timerRef.current);
    };
  }, []);

  const rawSizes = propSizes ?? storedSizes;
  const normalized = React.useMemo(
    () => normalizeSplitSizes(rawSizes, count),
    [JSON.stringify(rawSizes), count]
  );

  // 初次挂载时把当前比例写入 dataModel 的默认路径（未提供显式 sizes 时）。
  React.useEffect(() => {
    if (propSizes === undefined && !Array.isArray(storedSizes)) {
      context.dataContext.set(dataPath, normalized);
    }
  }, [dataPath, propSizes === undefined, storedSizes !== undefined]);

  const requestedDir = props.direction === "vertical" ? "vertical" : "horizontal";
  const direction = requestedDir === "horizontal" && narrow ? "vertical" : requestedDir;

  const panelIds = React.useMemo(() => Array.from({ length: count }, (_, i) => `pane${i}`), [count]);
  const defaultLayout = React.useMemo(() => sizesToLayout(panelIds, normalized), [panelIds, normalized]);

  React.useEffect(() => {
    const key = JSON.stringify([direction, normalized]);
    if (lastAppliedRef.current === key) return;
    lastAppliedRef.current = key;
    groupRef.current?.setLayout(defaultLayout);
  }, [direction, normalized, defaultLayout]);

  const onLayoutChanged = (layout: Record<string, number>, meta?: { isUserInteraction?: boolean }) => {
    if (meta && meta.isUserInteraction === false) return;
    const next = normalizeSplitSizes(panelIds.map((id) => layout[id]), count);
    if (timerRef.current) clearTimeout(timerRef.current);
    timerRef.current = setTimeout(() => {
      timerRef.current = null;
      context.dataContext.set(dataPath, next);
    }, 300);
  };

  const nodes: React.ReactNode[] = [];
  childRefs.forEach((ref, index) => {
    if (index > 0) {
      nodes.push(
        h(PanelSeparator, {
          key: `sep-${index}`,
          className: `a2ui-split-separator a2ui-split-sep-${direction}`,
        })
      );
    }
    nodes.push(
      h(
        Panel,
        {
          key: `panel-${index}`,
          id: panelIds[index],
          defaultSize: `${normalized[index]}%`,
          minSize: "5%",
          className: "a2ui-split-panel",
        },
        renderRef(buildChild, ref, `panel-child-${index}`, context.dataContext.path)
      )
    );
  });

  return h(
    "div",
    {
      ref: wrapRef,
      className: "a2ui-split-wrap",
      "data-direction": direction,
      style: weightStyle(props),
    },
    h(
      Group,
      {
        key: direction,
        groupRef,
        orientation: direction,
        defaultLayout,
        onLayoutChanged,
        className: "a2ui-split-group",
      },
      nodes
    )
  );
}

function renderConversationView({ props }: RenderArgs): React.ReactNode {
  const ctx = React.useContext(WorkspaceWindowContext);
  const streamOpts = streamOptionsFromProps(props);
  return h(
    "div",
    { className: "a2ui-host-view a2ui-conversation-view", "data-stream-layout": streamOpts.layout ?? "bubble", style: weightStyle(props) },
    ctx
      ? ctx.renderMessageStream
        ? ctx.renderMessageStream(streamOpts)
        : ctx.renderConversation()
      : h(
          "div",
          { className: "a2ui-host-placeholder" },
          "会话视图已就绪：当前未挂载窗口会话上下文，接入 WorkspaceWindowContext 后显示实时会话。"
        )
  );
}

function streamOptionsFromProps(props: Record<string, unknown>): import("./context").StreamViewOptions {
  const layout: import("./context").StreamViewOptions["layout"] =
    props.layout === "compact" || props.layout === "card" || props.layout === "log" || props.layout === "bubble"
      ? props.layout
      : undefined;
  return {
    ...(layout ? { layout } : {}),
    ...(typeof props.showTools === "boolean" ? { showTools: props.showTools } : {}),
    ...(typeof props.showReasoning === "boolean" ? { showReasoning: props.showReasoning } : {}),
    ...(typeof props.showTimestamps === "boolean" ? { showTimestamps: props.showTimestamps } : {}),
    ...(typeof props.compactTools === "boolean" ? { compactTools: props.compactTools } : {}),
    ...(typeof props.headerText === "string" ? { headerText: props.headerText } : {}),
    ...(typeof props.emptyText === "string" ? { emptyText: props.emptyText } : {}),
  };
}

function renderSidebarView({ props }: RenderArgs): React.ReactNode {
  const ctx = React.useContext(WorkspaceWindowContext);
  const width =
    typeof props.width === "number" && Number.isFinite(props.width)
      ? Math.min(720, Math.max(160, Math.round(props.width)))
      : undefined;
  return h(
    "div",
    {
      className: "a2ui-host-view a2ui-sidebar-view",
      "data-a2ui-sidebar": "true",
      style: { ...weightStyle(props), ...(width ? { width: `${width}px`, flexShrink: 0 } : {}) },
    },
    ctx?.renderSidebar
      ? ctx.renderSidebar({ ...(width ? { width } : {}) })
      : h("div", { className: "a2ui-host-placeholder" }, "会话侧栏（未挂载窗口上下文）")
  );
}

function renderComposerView({ props }: RenderArgs): React.ReactNode {
  const ctx = React.useContext(WorkspaceWindowContext);
  const placeholder = typeof props.placeholder === "string" ? props.placeholder : undefined;
  // 输入框固定自然高度（flex: 0 0 auto），不应用 weight 拉伸，保证任何布局下完整可见。
  return h(
    "div",
    { className: "a2ui-host-view a2ui-composer-view", "data-a2ui-composer": "true" },
    ctx?.renderComposer
      ? ctx.renderComposer({ ...(placeholder !== undefined ? { placeholder } : {}) })
      : h("div", { className: "a2ui-host-placeholder" }, "消息输入框（未挂载窗口上下文）")
  );
}

function renderBrowserView({ props }: RenderArgs): React.ReactNode {
  const ctx = React.useContext(WorkspaceWindowContext);
  const instanceId = typeof props.instanceId === "string" && props.instanceId.length > 0 ? props.instanceId : undefined;
  return h(
    "div",
    { className: "a2ui-host-view a2ui-browser-view", style: weightStyle(props) },
    ctx
      ? instanceId !== undefined
        ? ctx.renderBrowser(instanceId)
        : ctx.renderBrowser()
      : h(
          "div",
          { className: "a2ui-host-placeholder" },
          instanceId ? `浏览器实例 ${instanceId}：未挂载窗口上下文` : "内嵌浏览器视图：未挂载窗口上下文"
        )
  );
}

function renderStatGroup({ props, buildChild, context }: RenderArgs): React.ReactNode {
  return h(
    "div",
    { className: "a2ui-stat-group", style: weightStyle(props), role: "group" },
    renderList(buildChild, props.children, context.dataContext.path)
  );
}

function renderStat({ props }: RenderArgs): React.ReactNode {
  const trend = props.trend === "up" || props.trend === "down" || props.trend === "flat" ? props.trend : undefined;
  return h(
    "div",
    { className: `a2ui-stat${trend ? ` a2ui-stat-${trend}` : ""}`, "data-trend": trend, style: weightStyle(props) },
    h("div", { className: "a2ui-stat-label" }, asString(props.label)),
    h("div", { className: "a2ui-stat-main" },
      h("span", { className: "a2ui-stat-value" }, asString(props.value)),
      trend === "up"
        ? h(ArrowUpIcon, { size: 13, className: "a2ui-stat-arrow a2ui-tone-success-text" })
        : trend === "down"
          ? h(ArrowDownIcon, { size: 13, className: "a2ui-stat-arrow a2ui-tone-error-text" })
          : null
    ),
    props.deltaText !== undefined && props.deltaText !== null && props.deltaText !== ""
      ? h("div", { className: "a2ui-stat-delta" }, asString(props.deltaText))
      : null
  );
}

function renderTrend({ props }: RenderArgs): React.ReactNode {
  const kind = props.kind === "bar" ? "bar" : "line";
  const rawPoints = Array.isArray(props.points)
    ? (props.points as unknown[]).map((v) => Number(v)).filter((v) => Number.isFinite(v))
    : [];
  const maxPoints = typeof props.maxPoints === "number" ? props.maxPoints : undefined;
  const geo = computeTrendGeometry(rawPoints, kind, maxPoints);
  const label = props.label !== undefined && props.label !== null ? asString(props.label) : undefined;

  const svgChildren: React.ReactNode[] = [];
  geo.gridY.forEach((y, i) => {
    svgChildren.push(
      h("line", {
        key: `grid-${i}`,
        x1: 6,
        x2: 234,
        y1: y,
        y2: y,
        className: "a2ui-trend-grid",
        strokeWidth: 1,
      })
    );
  });
  svgChildren.push(
    h("line", {
      key: "baseline",
      x1: 6,
      x2: 234,
      y1: geo.baselineY,
      y2: geo.baselineY,
      className: "a2ui-trend-baseline",
      strokeWidth: 1,
    })
  );
  if (kind === "bar") {
    geo.bars.forEach((bar, i) => {
      svgChildren.push(
        h("rect", {
          key: `bar-${i}`,
          x: Math.round(bar.x * 100) / 100,
          y: Math.round(bar.y * 100) / 100,
          width: Math.round(bar.width * 100) / 100,
          height: Math.round(bar.height * 100) / 100,
          rx: 1,
          className: "a2ui-trend-bar",
        })
      );
    });
  } else if (geo.polyline) {
    svgChildren.push(
      h("polyline", {
        key: "polyline",
        points: geo.polyline,
        fill: "none",
        className: "a2ui-trend-line",
        strokeWidth: 2,
        strokeLinecap: "round",
        strokeLinejoin: "round",
      })
    );
  }

  return h(
    "div",
    { className: `a2ui-trend a2ui-trend-${kind}`, style: weightStyle(props) },
    label ? h("div", { className: "a2ui-trend-label" }, label) : null,
    h(
      "svg",
      {
        viewBox: "0 0 240 72",
        className: "a2ui-trend-svg",
        role: "img",
        "aria-label": label ?? "趋势图",
        preserveAspectRatio: "none",
      },
      svgChildren
    )
  );
}

function renderStepList({ props }: RenderArgs): React.ReactNode {
  const items = Array.isArray(props.items)
    ? (props.items as Array<{ title?: unknown; status?: unknown; detail?: unknown }>).slice(0, 200)
    : [];
  const statusLabel: Record<string, string> = {
    pending: "待执行",
    running: "进行中",
    done: "已完成",
    error: "失败",
  };
  return h(
    "ol",
    { className: "a2ui-step-list", style: weightStyle(props) },
    items.map((item, index) => {
      const status = item.status === "running" || item.status === "done" || item.status === "error" ? item.status : "pending";
      const icon =
        status === "done"
          ? h(CheckIcon, { size: 13 })
          : status === "running"
            ? h(Loader2Icon, { size: 13, className: "a2ui-spin" })
            : status === "error"
              ? h(AlertTriangleIcon, { size: 13 })
              : h(ClockIcon, { size: 12 });
      return h(
        "li",
        { key: index, className: `a2ui-step a2ui-step-${status}`, "data-status": status },
        h("span", { className: "a2ui-step-icon", "aria-hidden": true }, icon),
        h(
          "div",
          { className: "a2ui-step-body" },
          h("div", { className: "a2ui-step-head" },
            h("span", { className: "a2ui-step-title" }, asString(item.title)),
            h("span", { className: "a2ui-step-status" }, statusLabel[status])
          ),
          item.detail !== undefined && item.detail !== null && item.detail !== ""
            ? h("div", { className: "a2ui-step-detail" }, asString(item.detail))
            : null
        )
      );
    })
  );
}

function renderDataTable({ props }: RenderArgs): React.ReactNode {
  const columns = Array.isArray(props.columns)
    ? (props.columns as Array<{ key?: unknown; label?: unknown }>)
    : [];
  const rows = Array.isArray(props.rows) ? (props.rows as Array<Record<string, unknown>>).slice(0, 200) : [];
  return h(
    "div",
    { className: "a2ui-table-wrap", style: weightStyle(props) },
    h(
      "table",
      { className: "a2ui-table" },
      h(
        "thead",
        null,
        h(
          "tr",
          null,
          columns.map((col, i) => h("th", { key: i, scope: "col" }, asString(col.label, asString(col.key))))
        )
      ),
      h(
        "tbody",
        null,
        rows.length === 0
          ? h(
              "tr",
              null,
              h("td", { colSpan: Math.max(1, columns.length), className: "a2ui-table-empty" }, "暂无数据")
            )
          : rows.map((row, rIdx) =>
              h(
                "tr",
                { key: rIdx },
                columns.map((col, cIdx) => {
                  const cell = row ? row[String(col.key)] : undefined;
                  const text =
                    cell === null || cell === undefined
                      ? ""
                      : typeof cell === "boolean"
                        ? cell
                          ? "是"
                          : "否"
                        : String(cell);
                  return h("td", { key: cIdx }, text);
                })
              )
            )
      )
    )
  );
}

function renderBadge({ props }: RenderArgs): React.ReactNode {
  const tone =
    props.tone === "primary" || props.tone === "success" || props.tone === "warning" || props.tone === "error"
      ? props.tone
      : "neutral";
  const uiVariant = tone === "primary" ? "default" : tone === "error" ? "destructive" : "secondary";
  return h(
    "span",
    { className: "a2ui-badge-wrap", style: weightStyle(props) },
    h(
      UiBadge,
      {
        variant: uiVariant,
        className: `a2ui-badge a2ui-tone-${tone}`,
      },
      asString(props.text)
    )
  );
}

/**
 * 为指定二级风格生成 24 个组件的 React 实现；schema 原封不动复用 api.schema。
 * 每个实现把根节点包在 .a2ui-skin-<style>（data-a2ui-style）容器里以承载局部皮肤变量。
 */
export function buildSkinRenderers(style: string): Record<string, ViewFn> {
  return {
    Row: buildRowLike("row"),
    Column: buildRowLike("column"),
    List: renderListBox,
    Card: renderCard,
    Text: renderText,
    Button: null as unknown as ViewFn, // 由调用方注入带 handlersRef 的实现
    TextField: renderTextField,
    CheckBox: renderCheckBox,
    Switch: renderSwitch,
    ChoicePicker: renderChoicePicker(style) as unknown as ViewFn,
    Divider: renderDivider,
    Tabs: renderTabs,
    Split: SplitView,
    ConversationView: renderConversationView,
    MessageStreamView: renderConversationView,
    SidebarView: renderSidebarView,
    ComposerView: renderComposerView,
    BrowserView: renderBrowserView,
    StatGroup: renderStatGroup,
    Stat: renderStat,
    Trend: renderTrend,
    StepList: renderStepList,
    DataTable: renderDataTable,
    Badge: renderBadge,
  };
}

export function makeComponentRenderFn(
  name: string,
  view: ViewFn,
  style: string,
  handlersRef: HandlersRef
): React.FC<RenderArgs> {
  const resolvedView: ViewFn = name === "Button" ? (renderButton(handlersRef) as ViewFn) : view;
  const Wrapped = (args: RenderArgs): React.ReactNode => {
    const node = resolvedView(args);
    if (args.context.componentModel.id === "root") {
      return h(
        "div",
        {
          className: `a2ui-skin-${style} a2ui-root`,
          "data-a2ui-style": style,
          "data-a2ui-root-component": name,
        },
        node
      );
    }
    return node;
  };
  Wrapped.displayName = `IrisA2ui_${style}_${name}`;
  return Wrapped;
}
