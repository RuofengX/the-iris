// Iris 桌面端「对话」页设计（OpenPencil Design JSX）。
// 结构对照 AI Elements（conversation / message / reasoning / tool / prompt-input / suggestion）：
// 会话消息流、思考块、工具调用卡片、响应动作、输入框与建议。
// 主题变量来自 shadcn/ui 的中性色板，Light / Dark 两个模式同一套变量。

const theme = defineVars(
  'Theme',
  {
    Background: '#FFFFFF',
    Foreground: '#0A0A0A',
    Card: '#FFFFFF',
    Muted: '#F5F5F5',
    MutedForeground: '#737373',
    Border: '#E5E5E5',
    Secondary: '#F5F5F5',
    SecondaryForeground: '#171717',
    Primary: '#171717',
    PrimaryForeground: '#FAFAFA',
    Accent: '#F5F5F5',
    Success: '#166534',
    SuccessSoft: '#DCFCE7',
    Running: '#B45309',
    CodeBlock: '#F5F5F5',
  },
  { mode: 'Light' },
)

const dark = defineMode(theme, 'Dark', {
  Background: '#0A0A0A',
  Foreground: '#FAFAFA',
  Card: '#0A0A0A',
  Muted: '#262626',
  MutedForeground: '#A3A3A3',
  Border: '#262626',
  Secondary: '#262626',
  SecondaryForeground: '#FAFAFA',
  Primary: '#E5E5E5',
  PrimaryForeground: '#171717',
  Accent: '#262626',
  Success: '#4ADE80',
  SuccessSoft: '#14331F',
  Running: '#FBBF24',
  CodeBlock: '#171717',
})

const SANS = 'Noto Sans SC'
const MONO = 'Geist Mono'

function NavItem({ icon, label, active, badge }) {
  return (
    <Frame
      name={label}
      w="fill"
      h={36}
      flex="row"
      items="center"
      gap={10}
      px={12}
      rounded={8}
      bg={active ? theme.Secondary : theme.Background}
    >
      <Icon name={icon} w={16} h={16} color={active ? theme.Foreground : theme.MutedForeground} />
      <Text
        name="Label"
        font={SANS}
        size={13}
        weight={active ? 'medium' : 'normal'}
        color={active ? theme.SecondaryForeground : theme.MutedForeground}
      >
        {label}
      </Text>
      {badge ? (
        <Frame name="Badge" w={18} h={18} flex="row" items="center" justify="center" rounded={9} bg={theme.Accent}>
          <Text font={MONO} size={10} weight="medium" color={theme.Foreground}>{badge}</Text>
        </Frame>
      ) : null}
    </Frame>
  )
}

function ActionButton({ icon }) {
  return (
    <Frame
      name="Action"
      w={28}
      h={28}
      flex="row"
      items="center"
      justify="center"
      rounded={6}
    >
      <Icon name={icon} w={16} h={16} color={theme.MutedForeground} />
    </Frame>
  )
}

function MessageActions() {
  return (
    <Frame name="MessageActions" flex="row" items="center" gap={4}>
      <ActionButton icon="lucide:copy" />
      <ActionButton icon="lucide:refresh-cw" />
      <ActionButton icon="lucide:thumbs-up" />
      <ActionButton icon="lucide:thumbs-down" />
      <ActionButton icon="lucide:ellipsis" />
    </Frame>
  )
}

function ToolHeader({ icon, name, state, stateLabel, stateColor, stateBg, chevron = true }) {
  return (
    <Frame name="ToolHeader" w="fill" flex="row" items="center" justify="between" px={12} py={10}>
      <Frame flex="row" items="center" gap={8}>
        <Icon name={icon} w={16} h={16} color={theme.MutedForeground} />
        <Text font={MONO} size={13} weight="medium" color={theme.Foreground}>{name}</Text>
      </Frame>
      <Frame flex="row" items="center" gap={8}>
        <Frame flex="row" items="center" gap={6} rounded={999} px={8} py={3} bg={stateBg}>
          <Ellipse w={6} h={6} bg={stateColor} />
          <Text font={SANS} size={11} weight="medium" color={stateColor}>{stateLabel}</Text>
        </Frame>
        {chevron ? <Icon name="lucide:chevron-down" w={16} h={16} color={theme.MutedForeground} /> : null}
      </Frame>
    </Frame>
  )
}

function CodeBlock({ code }) {
  return (
    <Frame name="CodeBlock" w="fill" rounded={8} p={12} bg={theme.CodeBlock}>
      <Text font={MONO} size={12} lineHeight="170%" color={theme.Foreground}>{code}</Text>
    </Frame>
  )
}

function FieldLabel({ children }) {
  return (
    <Text font={SANS} size={11} weight="medium" color={theme.MutedForeground} letterSpacing={0.6}>
      {children}
    </Text>
  )
}

function ToolCard({ icon, name, stateLabel, stateColor, stateBg, chevron, params, result }) {
  return (
    <Frame
      name="Tool"
      w="fill"
      flex="col"
      rounded={8}
      bg={theme.Card}
      stroke={theme.Border}
      strokeWidth={1}
      strokeAlign="inside"
      overflow="hidden"
    >
      <ToolHeader
        icon={icon}
        name={name}
        stateLabel={stateLabel}
        stateColor={stateColor}
        stateBg={stateBg}
        chevron={chevron}
      />
      {params ? (
        <Frame name="ToolContent" w="fill" flex="col" gap={10} px={12} pb={12} pt={2}>
          <Frame flex="col" gap={6} w="fill">
            <FieldLabel>参数</FieldLabel>
            <CodeBlock code={params} />
          </Frame>
          {result ? (
            <Frame flex="col" gap={6} w="fill">
              <FieldLabel>结果</FieldLabel>
              <CodeBlock code={result} />
            </Frame>
          ) : null}
        </Frame>
      ) : null}
    </Frame>
  )
}

function Reasoning({ label, streaming }) {
  return (
    <Frame name="Reasoning" w="fill" flex="row" items="center" gap={8}>
      <Icon name="lucide:brain" w={16} h={16} color={theme.MutedForeground} />
      <Text font={SANS} size={13} color={theme.MutedForeground}>{label}</Text>
      {streaming ? (
        <Frame flex="row" items="center" gap={0} />
      ) : (
        <Icon name="lucide:chevron-down" w={16} h={16} color={theme.MutedForeground} />
      )}
    </Frame>
  )
}

function UserBubble({ children }) {
  return (
    <Frame name="Message · user" w="fill" flex="row" justify="end">
      <Frame
        name="MessageContent"
        flex="col"
        rounded={10}
        px={16}
        py={12}
        bg={theme.Secondary}
        maxW={560}
      >
        <Text font={SANS} size={14} lineHeight="160%" color={theme.SecondaryForeground}>
          {children}
        </Text>
      </Frame>
    </Frame>
  )
}

function AssistantMessage({ children }) {
  return (
    <Frame name="Message · assistant" w="fill" flex="col" gap={10}>
      {children}
    </Frame>
  )
}

function ResponseText({ children }) {
  return (
    <Text markdown w="fill" font={SANS} size={14} lineHeight="170%" color={theme.Foreground}>
      {children}
    </Text>
  )
}

function SuggestionChip({ label, icon }) {
  return (
    <Frame
      name={label}
      flex="row"
      items="center"
      gap={6}
      rounded={999}
      px={14}
      py={6}
      bg={theme.Background}
      stroke={theme.Border}
      strokeWidth={1}
      strokeAlign="inside"
    >
      {icon ? <Icon name={icon} w={14} h={14} color={theme.MutedForeground} /> : null}
      <Text font={SANS} size={13} color={theme.Foreground}>{label}</Text>
    </Frame>
  )
}

function IconButton({ icon, tone = 'muted', size = 32 }) {
  return (
    <Frame
      name="IconButton"
      w={size}
      h={size}
      flex="row"
      items="center"
      justify="center"
      rounded={size / 2}
    >
      <Icon name={icon} w={18} h={18} color={tone === 'muted' ? theme.MutedForeground : theme.Foreground} />
    </Frame>
  )
}

function PromptInput() {
  return (
    <Frame
      name="PromptInput"
      w="fill"
      flex="col"
      gap={6}
      rounded={16}
      p={12}
      bg={theme.Background}
      stroke={theme.Border}
      strokeWidth={1}
      strokeAlign="inside"
      shadow="0 1 2 #00000014"
    >
      <Frame name="PromptInputBody" w="fill" flex="col" px={4} py={6}>
        <Text name="Placeholder" w="fill" font={SANS} size={14} lineHeight="160%" color={theme.MutedForeground}>
          输入消息，Enter 发送，Shift+Enter 换行
        </Text>
      </Frame>
      <Frame name="PromptInputFooter" w="fill" flex="row" items="center" justify="between">
        <Frame name="PromptInputTools" flex="row" items="center" gap={4}>
          <IconButton icon="lucide:plus" />
          <IconButton icon="lucide:paperclip" />
          <Frame
            name="ModelSelect"
            flex="row"
            items="center"
            gap={6}
            h={28}
            px={10}
            rounded={999}
            bg={theme.Accent}
          >
            <Icon name="lucide:bot" w={14} h={14} color={theme.MutedForeground} />
            <Text font={MONO} size={12} color={theme.Foreground}>iris-agent</Text>
            <Icon name="lucide:chevron-down" w={14} h={14} color={theme.MutedForeground} />
          </Frame>
        </Frame>
        <Frame name="PromptInputActions" flex="row" items="center" gap={6}>
          <Frame
            name="WebSearch"
            flex="row"
            items="center"
            gap={6}
            h={28}
            px={10}
            rounded={999}
            bg={theme.Accent}
          >
            <Icon name="lucide:globe" w={14} h={14} color={theme.MutedForeground} />
            <Text font={SANS} size={12} color={theme.Foreground}>联网</Text>
          </Frame>
          <Frame
            name="PromptInputSubmit"
            w={32}
            h={32}
            flex="row"
            items="center"
            justify="center"
            rounded={16}
            bg={theme.Primary}
          >
            <Icon name="lucide:arrow-up" w={18} h={18} color={theme.PrimaryForeground} />
          </Frame>
        </Frame>
      </Frame>
    </Frame>
  )
}

function Sidebar() {
  const nav = [
    { icon: 'lucide:message-square', label: '对话', active: true },
    { icon: 'lucide:bot', label: '智能体', badge: '3' },
    { icon: 'lucide:network', label: '图谱' },
    { icon: 'lucide:box', label: '沙盒', badge: '3' },
  ]
  const recent = [
    { label: '检查沙盒状态', active: true },
    { label: '重构对话页' },
    { label: '部署 WSL2 工具' },
  ]
  return (
    <Frame
      name="Sidebar"
      w={240}
      h="fill"
      flex="col"
      gap={4}
      p={12}
      bg={theme.Background}
      stroke={theme.Border}
      strokeWidth={1}
      strokeAlign="inside"
    >
      <Frame name="Brand" w="fill" flex="row" items="center" justify="between" px={4} pb={8}>
        <Frame flex="row" items="center" gap={10}>
          <Frame w={28} h={28} flex="row" items="center" justify="center" rounded={8} bg={theme.Primary}>
            <Icon name="lucide:sparkles" w={16} h={16} color={theme.PrimaryForeground} />
          </Frame>
          <Text font={SANS} size={15} weight="semibold" color={theme.Foreground}>Iris</Text>
        </Frame>
        <IconButton icon="lucide:panel-left" size={28} />
      </Frame>

      <Frame
        name="NewChat"
        w="fill"
        h={36}
        flex="row"
        items="center"
        gap={8}
        px={12}
        rounded={8}
        bg={theme.Background}
        stroke={theme.Border}
        strokeWidth={1}
        strokeAlign="inside"
      >
        <Icon name="lucide:plus" w={16} h={16} color={theme.Foreground} />
        <Text font={SANS} size={13} weight="medium" color={theme.Foreground}>新对话</Text>
      </Frame>

      <Frame flex="col" gap={2} w="fill" pt={16}>
        <Text font={SANS} size={11} weight="medium" color={theme.MutedForeground} letterSpacing={0.6} px={12} pb={4}>
          工作区
        </Text>
        {nav.map((item) => (
          <NavItem key={item.label} icon={item.icon} label={item.label} active={item.active} badge={item.badge} />
        ))}
      </Frame>

      <Frame flex="col" gap={2} w="fill" pt={16}>
        <Text font={SANS} size={11} weight="medium" color={theme.MutedForeground} letterSpacing={0.6} px={12} pb={4}>
          最近会话
        </Text>
        {recent.map((item) => (
          <Frame
            key={item.label}
            w="fill"
            h={32}
            flex="row"
            items="center"
            px={12}
            rounded={6}
            bg={item.active ? theme.Secondary : theme.Background}
          >
            <Text
              font={SANS}
              size={13}
              color={item.active ? theme.SecondaryForeground : theme.MutedForeground}
            >
              {item.label}
            </Text>
          </Frame>
        ))}
      </Frame>

      <Frame name="Spacer" grow={1} />

      <Frame name="NavFooter" flex="col" gap={2} w="fill" pb={4}>
        <NavItem icon="lucide:settings" label="设置" />
      </Frame>
      <Frame name="Account" w="fill" flex="row" items="center" gap={10} px={8} py={8}>
        <Frame w={28} h={28} flex="row" items="center" justify="center" rounded={14} bg={theme.Accent}>
          <Text font={MONO} size={12} weight="medium" color={theme.Foreground}>R</Text>
        </Frame>
        <Frame flex="col" gap={0}>
          <Text font={MONO} size={12} weight="medium" color={theme.Foreground}>ruofeng</Text>
          <Text font={SANS} size={11} color={theme.MutedForeground}>本机 · 已连接</Text>
        </Frame>
      </Frame>
    </Frame>
  )
}

function TopBar() {
  return (
    <Frame
      name="TopBar"
      w="fill"
      h={56}
      flex="row"
      items="center"
      justify="between"
      px={24}
      bg={theme.Background}
      stroke={theme.Border}
      strokeWidth={1}
      strokeAlign="inside"
    >
      <Frame flex="row" items="center" gap={10}>
        <Text font={SANS} size={16} weight="semibold" color={theme.Foreground}>对话</Text>
        <Frame name="Status" flex="row" items="center" gap={6} rounded={999} px={8} py={3} bg={theme.SuccessSoft}>
          <Ellipse w={6} h={6} bg={theme.Success} />
          <Text font={SANS} size={11} weight="medium" color={theme.Success}>后端运行中</Text>
        </Frame>
      </Frame>
      <Frame flex="row" items="center" gap={8}>
        <Frame
          name="ContextPill"
          flex="row"
          items="center"
          gap={6}
          h={28}
          px={10}
          rounded={999}
          bg={theme.Accent}
        >
          <Icon name="lucide:brain" w={14} h={14} color={theme.MutedForeground} />
          <Text font={MONO} size={12} color={theme.Foreground}>deepseek-chat</Text>
          <Icon name="lucide:chevron-down" w={14} h={14} color={theme.MutedForeground} />
        </Frame>
        <IconButton icon="lucide:ellipsis" size={28} />
      </Frame>
    </Frame>
  )
}

function Conversation() {
  return (
    <Frame name="ConversationArea" w="fill" grow={1} justify="start" items="center" overflow="hidden">
      <Frame name="Conversation" w={760} flex="col" gap={20} pt={20} pb={4}>
        <UserBubble>帮我检查一下沙盒里 podman 的状态，顺便看看图推理跑到哪了。</UserBubble>

        <AssistantMessage>
          <Reasoning label="思考了 4 秒" />

          <ToolCard
            icon="lucide:wrench"
            name="shell"
            stateLabel="完成"
            stateColor={theme.Success}
            stateBg={theme.SuccessSoft}
            params={'{ "command": "podman ps --format json" }'}
            result={'"iris" 运行中 · "work" 运行中 · "scratch" 已停止'}
          />

          <ResponseText>
            {`**三个沙盒里有两个在运行。**

- \`iris\` — 运行中，端口 4723
- \`work\` — 运行中
- \`scratch\` — 已停止

图谱已跑到第 12 个节点，还有 3 个在排队。`}
          </ResponseText>

          <MessageActions />
        </AssistantMessage>

        <UserBubble>把 scratch 也启动吧，然后用图谱跑完剩下的节点。</UserBubble>

        <AssistantMessage>
          <Reasoning label="正在思考…" streaming />
          <ToolCard
            icon="lucide:loader"
            name="boxes.start"
            stateLabel="运行中"
            stateColor={theme.Running}
            stateBg={theme.Accent}
            chevron={false}
            params={'{ "tenant": "scratch" }'}
          />
          <Frame name="Shimmer" flex="col" gap={8} w="fill">
            <Frame w="80%" h={12} rounded={6} bg={theme.Accent} />
            <Frame w="56%" h={12} rounded={6} bg={theme.Accent} />
          </Frame>
        </AssistantMessage>
      </Frame>
    </Frame>
  )
}

function Composer() {
  const suggestions = [
    { label: '查看图谱进度', icon: 'lucide:network' },
    { label: '列出所有沙盒', icon: 'lucide:box' },
    { label: '停止所有容器', icon: 'lucide:square' },
    { label: '打开设置', icon: 'lucide:settings' },
  ]
  return (
    <Frame name="ComposerArea" w="fill" flex="row" justify="center" px={24} pb={16} pt={8}>
      <Frame name="Composer" w={760} flex="col" gap={10}>
        <Frame name="Suggestions" w="fill" flex="row" items="center" gap={8} wrap>
          {suggestions.map((s) => (
            <SuggestionChip key={s.label} label={s.label} icon={s.icon} />
          ))}
        </Frame>
        <PromptInput />
        <Text font={SANS} size={11} color={theme.MutedForeground} textAlign="center" w="fill">
          Iris 可能出错，请核对重要信息。会话保存在本机。
        </Text>
      </Frame>
    </Frame>
  )
}

function Screen({ name, x, mode }) {
  return (
    <Frame
      name={name}
      x={x}
      y={0}
      w={1440}
      h={1100}
      flex="row"
      bg={theme.Background}
      mode={mode}
    >
      <Sidebar />
      <Frame name="Main" w="fill" h="fill" flex="col" bg={theme.Background}>
        <TopBar />
        <Conversation />
        <Composer />
      </Frame>
    </Frame>
  )
}

return (
  <>
    {Screen({ name: 'Iris 对话 · Light', x: 0 })}
    {Screen({ name: 'Iris 对话 · Dark', x: 1520, mode: dark })}
  </>
)
