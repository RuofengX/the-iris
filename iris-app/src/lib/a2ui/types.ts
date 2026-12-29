// A2UI 工作区共享类型与皮肤元数据（纯 TypeScript，不依赖 React 或 CSS）。

export type A2uiStyle =
  | "iris"
  | "basic"
  | "shadcn"
  | "lobehub"
  | "m3e"
  | "copilotkit"
  | "void_default"
  | "void_aurora"
  | "void_capsule"
  | "void_console"
  | "void_dune"
  | "void_iris"
  | "void_orbit"
  | "void_paper";

export type UiMode = "preset_compact" | "a2ui_responsive";

export const A2UI_CATALOG_ID = "https://iris.local/catalogs/iris-main/v1/catalog.json";

export const A2UI_STYLES: readonly {
  id: A2uiStyle;
  label: string;
  group: "kit" | "voidable";
  description: string;
  swatch: string;
}[] = [
  {
    id: "iris",
    label: "Iris 原生",
    group: "kit",
    description: "Compact Chrome 1.0：4px 圆角、26px 控件高、本地 Noto 字体，与紧凑外壳一致",
    swatch: "#35536d",
  },
  {
    id: "basic",
    label: "官方 Basic",
    group: "kit",
    description: "官方 Basic 参考参数：4px 圆角、16px 正文字号、作用域内 --a2ui-* 变量",
    swatch: "#1177ee",
  },
  {
    id: "shadcn",
    label: "ShadCN 极简",
    group: "kit",
    description: "zinc 中性灰阶、8px 卡片圆角、黑白对比主按钮与标准留白",
    swatch: "#18181b",
  },
  {
    id: "lobehub",
    label: "LobeHub 产品风",
    group: "kit",
    description: "CSS 点阵画布、12px 卡片轻阴影、胶囊按钮与卡片化指标趋势",
    swatch: "#1677ff",
  },
  {
    id: "m3e",
    label: "Material 3 Expressive",
    group: "kit",
    description: "#6750a4 主色、Tonal 色块容器、全胶囊控件、Chip 与大圆角卡片",
    swatch: "#6750a4",
  },
  {
    id: "copilotkit",
    label: "CopilotKit 工作流",
    group: "kit",
    description: "#007bff 品牌蓝、浅灰画布、步骤工作流卡片与蓝色细描边",
    swatch: "#007bff",
  },
  {
    id: "void_default",
    label: "Voidable · 默认",
    group: "voidable",
    description: "中性 hue 250 / chroma 0，4px 圆角，density 1.0",
    swatch: "#6c6c6c",
  },
  {
    id: "void_aurora",
    label: "Voidable · 青绿",
    group: "voidable",
    description: "hue 162 / chroma 0.19 青绿色板，8px 圆角与纯 CSS 极光边缘点缀",
    swatch: "#00a05b",
  },
  {
    id: "void_capsule",
    label: "Voidable · 胶囊",
    group: "voidable",
    description: "hue 270 / chroma 0 色板，999px 全胶囊控件，density 1.05",
    swatch: "#555555",
  },
  {
    id: "void_console",
    label: "Voidable · 终端",
    group: "voidable",
    description: "hue 155 终端绿、0px 直角、density 0.8，深浅模式均保持深色终端与等宽字体",
    swatch: "#009c50",
  },
  {
    id: "void_dune",
    label: "Voidable · 琥珀",
    group: "voidable",
    description: "hue 40 / chroma 0.15 暖琥珀色板，10px 圆角，density 1.12 舒展留白",
    swatch: "#c85b32",
  },
  {
    id: "void_iris",
    label: "Voidable · 紫",
    group: "voidable",
    description: "hue 288 / chroma 0.17 紫罗兰色板，6px 圆角，density 1.0",
    swatch: "#7e6ade",
  },
  {
    id: "void_orbit",
    label: "Voidable · 锐利",
    group: "voidable",
    description: "hue 250 冷灰色板，2px 锐利圆角，density 0.95",
    swatch: "#5b6472",
  },
  {
    id: "void_paper",
    label: "Voidable · 纸张",
    group: "voidable",
    description: "低饱和暖纸色板与米纸底深墨字，2px 圆角，标题使用本地/系统衬线回退栈",
    swatch: "#526480",
  },
];

export type WorkspaceActionEvent = {
  name: string;
  context?: Record<string, unknown>;
  userMessage?: string;
};

export type WorkspaceActionHandlers = {
  onAction?: (event: WorkspaceActionEvent) => void;
  onError?: (message: string) => void;
};
