# design

Iris 桌面端的设计工作区。设计软件是 OpenPencil（开源 Figma 替代，`.fig` 文件格式），
工具链装在 `design/` 的 devDependencies 里，不污染根工作区：

- `@open-pencil/cli` — 无头命令行 `openpencil`，读写 `.fig`、渲染设计 JSX、导出 PNG/SVG/代码
- `@open-pencil/mcp` — MCP 服务端，供编码智能体连接运行中的 OpenPencil 应用

## 文件

- `iris-chat.fig` — 对话页设计稿：`Iris 对话 · Light` 与 `Iris 对话 · Dark` 两块画板
  （1440×1100），同文件内含 `Theme` 变量集合的两个模式。
- `src/iris-chat.jsx` — 设计稿的来源（OpenPencil Design JSX）。改设计改这里，再重新渲染，
  `.fig` 里的图层结构、变量和模式都由它生成。

## 用法

```sh
cd design
npm install                      # 装 openpencil 与 MCP
npx openpencil info iris-chat.fig
npx openpencil export iris-chat.fig -f png -o iris-chat.png
npx openpencil lint iris-chat.fig
```

从 JSX 重新生成 `iris-chat.fig`：

```sh
cd design
bash scripts/render.sh
```

在浏览器或桌面应用里打开 `iris-chat.fig` 可编辑。桌面应用（Linux 打包需要 WebKitGTK）
从 OpenPencil 官方发布页获取；也可直接用在线版 cloud.openpencil.dev，把 `.fig` 拖进去。

## 对话页结构（对照 Vercel AI Elements）

页面按 AI Elements 的组件划分搭：
`Conversation` / `Message`（用户气泡与助手消息）/ `Reasoning`（思考块）/
`Tool`（工具卡片，含参数与结果）/ `MessageActions`（复制、重试、赞踩、更多）/
`Suggestion`（建议胶囊）/ `PromptInput`（输入区，含附件、模型选择、联网、发送）。
配色用 shadcn/ui 的中性色板，Light 与 Dark 由同一套 `Theme` 变量切换。
