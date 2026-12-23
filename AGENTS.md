# the-iris 项目规则

## 硬规则：永远不要造轮子

本项目的第一条规则。任何功能都先找现成实现，找不到才能自己写。

### 判断顺序

1. **依赖里有没有**：rig、rmcp、ratatui、tokio 及其生态是否已经提供。
2. **能不能直接调用**：官方 API、trait、工厂函数是否够用。
3. **能不能组合**：用两个现成类型拼出目标行为，胜过新造一个类型。
4. **只能自研时**：在提交信息里写明「为什么不复用」与「评估过哪些现成方案」。

第 4 步是唯一允许自研的入口。缺这一步说明，视为违规。

### 具体要求

- 事件、错误、消息、工具定义这类数据结构，能直接用上游类型就不要包装。
  例如流式事件直接透传 `rig_core::streaming::Item<StreamEvent>`，不自造同名枚举。
- 模型层用 rig 的 `DynModel`，工具层用 rig 的 `DynamicTool`，
  MCP 用官方 `rmcp`，终端用 `pty-process` 加 `vt100`，界面用 `ratatui`。
- 需要的新能力优先查上游文档与源码，再考虑第三方 crate，最后才自己写。
- 不复制粘贴改造上游代码。要么调用，要么提 issue，要么在文档里说明取舍。

### 反例（本项目真实踩过）

- 自造 `trait Model` 与 `trait Tools`，后来全部删掉换成 rig 的类型。
- 自造工具调用记录 `ToolCallRecord`。rig 的 `ToolResult` 已带调用 id 与名字。
- 自造 `InferEvent`。rig 的 `StreamEvent` 字段齐全，直接透传即可。
- 用 python 手写 JSON-RPC 假服务器做测试。改用 rmcp 自己的 `ServerHandler`。

### 允许自研的部分

- 本项目独有的编排：上下文作为唯一状态、推理循环、对话文件格式。
- 上游确实没有的东西，例如平台外壳适配与终端屏幕模拟的胶水层。
- 自研部分必须最小化，且不得与上游类型争夺同一个概念。

## 其他约定

- 工作区分 crate 在 `crates/`：`core`（公用抽象）、`infer`、`irish`、`khala`、`skill`、`boxes`、`e2e`；
  irish 与 khala 互不依赖。桌面端 `app` 是 `crates/desktop` 的单一 Tauri 应用（包名 `iris-app`，宿主装配与各组件集成直接放这里），前端在 `iris-app/`（React，旧 GPUI 实现已删）；
  需求与终态见 `docs/prd/iris-app.md`。
- 中文注释与文档，禁用 emoji。
- 一切接口异步（tokio）。
- 上下文是对话的唯一状态来源，推理只读写它。
- 提交信息末尾带 `Model:` trailer。
- 构建必须进 nix devShell，容器里没有 cc。
