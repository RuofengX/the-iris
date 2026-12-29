// 窗口级工作区上下文：把会话、浏览器与直聊能力绑定到当前窗口正在显示的会话身份。
import React from "react";

export interface StreamViewOptions {
  layout?: "bubble" | "compact" | "card" | "log";
  showTools?: boolean;
  showReasoning?: boolean;
  showTimestamps?: boolean;
  compactTools?: boolean;
  headerText?: string;
  emptyText?: string;
}

export interface WorkspaceWindowContextValue {
  agentRef: string;
  contextId: string;
  renderConversation: () => React.ReactNode;
  renderBrowser: (instanceId?: string) => React.ReactNode;
  sendVisibleMessage: (text: string) => void | Promise<void>;
  switchConversation: (conversationId: string) => void;
  openBrowserInstance: (instanceId: string) => void;
  openSettings: () => void;
  openTools: () => void;
  /** A2UI 画板中的左侧会话栏（未提供时回退到旧 renderConversation 外壳）。 */
  renderSidebar?: (options: { width?: number }) => React.ReactNode;
  /** A2UI 画板中的消息流（支持布局模式与过滤配置，由当前窗口会话驱动）。 */
  renderMessageStream?: (options: StreamViewOptions) => React.ReactNode;
  /** A2UI 画板中的消息输入框。 */
  renderComposer?: (options: { placeholder?: string }) => React.ReactNode;
}

export const WorkspaceWindowContext: React.Context<WorkspaceWindowContextValue | null> =
  React.createContext<WorkspaceWindowContextValue | null>(null);
