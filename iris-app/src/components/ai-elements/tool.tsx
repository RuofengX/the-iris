"use client"

import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from "@/components/ui/collapsible"
import { ToolFocusGlow } from "@/components/focus-atmosphere"
import {
  formatInputEcho,
  isToolRunning,
  parseToolOutput,
  runningStatusText,
  tokenizeJsonLine,
  type JsonToken,
  type OutputTone,
} from "@/lib/tool-terminal"
import type { ToolPart } from "@/lib/types"
import { cn } from "@/lib/utils"
import {
  CheckIcon,
  ChevronDownIcon,
  ClockIcon,
  LoaderCircleIcon,
  ShieldAlertIcon,
  XIcon,
} from "lucide-react"
import { useEffect, useMemo, useState, type ComponentProps } from "react"

// 直角灯箱：独立磨砂方框（0 圆角），仅运行中的工具点亮冷/暖灯膜。
export type ToolProps = ComponentProps<typeof Collapsible> & {
  active?: boolean
}

export const Tool = ({ className, active = false, children, ...props }: ToolProps) => (
  <Collapsible
    className={cn("term-tool-card group relative w-full rounded-none", className)}
    data-focus-active={active ? "true" : undefined}
    {...props}
  >
    <ToolFocusGlow active={active} />
    <div className="relative z-[2] overflow-hidden rounded-none">{children}</div>
  </Collapsible>
)

export const ToolContent = ({ className, ...props }: ComponentProps<typeof CollapsibleContent>) => (
  <CollapsibleContent className={cn("outline-none", className)} {...props} />
)

export type ToolHeaderProps = Omit<ComponentProps<typeof CollapsibleTrigger>, "children"> & {
  command: string
  args?: string
  tag?: string
  state: ToolPart["state"]
  errorText?: string
  canExpand?: boolean
}

const STATUS_LABELS: Record<string, string> = {
  "approval-requested": "待审批",
  "approval-responded": "已允许",
  "input-available": "执行中",
  "input-streaming": "准备中",
  "output-available": "已完成",
  "output-denied": "已拒绝",
  "output-error": "出错",
}

function isQuietStop(state: string, errorText?: string): boolean {
  return state === "output-error" && (errorText === "已取消" || errorText === "已中断")
}

function RunningElapsed() {
  const [seconds, setSeconds] = useState(0)
  useEffect(() => {
    const start = Date.now()
    const id = window.setInterval(() => {
      setSeconds(Math.floor((Date.now() - start) / 1000))
    }, 1000)
    return () => window.clearInterval(id)
  }, [])
  const mm = String(Math.floor(seconds / 60)).padStart(2, "0")
  const ss = String(seconds % 60).padStart(2, "0")
  return <span className="term-dur font-mono text-[10.5px]">{mm}:{ss}</span>
}

function StatusInline({ state, errorText }: { state: string; errorText?: string }) {
  if (isQuietStop(state, errorText)) {
    return <span className="term-status inline-flex items-center gap-1 text-muted-foreground">{errorText}</span>
  }
  if (state === "input-available" || state === "input-streaming") {
    return (
      <>
        <span className="term-status running inline-flex items-center gap-1 font-semibold">
          <LoaderCircleIcon className="size-3 animate-spin" strokeWidth={1.8} />
          {STATUS_LABELS[state]}
        </span>
        <RunningElapsed />
      </>
    )
  }
  if (state === "output-available") {
    return (
      <span className="term-status done inline-flex items-center gap-1">
        <CheckIcon className="size-3 text-foreground/75" strokeWidth={1.8} />
        {STATUS_LABELS[state]}
      </span>
    )
  }
  if (state === "output-denied") {
    return (
      <span className="term-status inline-flex items-center gap-1 text-muted-foreground">
        <XIcon className="size-3" strokeWidth={1.6} />
        {STATUS_LABELS[state]}
      </span>
    )
  }
  if (state === "output-error") {
    return (
      <span className="term-status inline-flex items-center gap-1 text-destructive">
        <XIcon className="size-3" strokeWidth={1.8} />
        {STATUS_LABELS[state]}
      </span>
    )
  }
  return (
    <span className="term-status inline-flex items-center gap-1 text-amber-600 dark:text-amber-400">
      {state === "approval-requested" ? (
        <ShieldAlertIcon className="size-3.5" strokeWidth={1.6} />
      ) : (
        <ClockIcon className="size-3.5" strokeWidth={1.6} />
      )}
      {STATUS_LABELS[state] ?? state}
    </span>
  )
}

export const ToolHeader = ({
  command,
  args,
  tag,
  state,
  canExpand = true,
  errorText,
  className,
  ...props
}: ToolHeaderProps) => (
  <CollapsibleTrigger
    type="button"
    className={cn("term-head flex h-[38px] w-full items-center gap-[9px] px-3 text-left outline-none", className)}
    {...props}
  >
    <svg className="term-prompt size-[13px] shrink-0" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth={1.7} strokeLinecap="square" aria-hidden="true">
      <path d="M3.5 4.5 8 8l-4.5 3.5M8.5 12h4" />
    </svg>
    <span className="min-w-0 flex-1 overflow-hidden text-ellipsis whitespace-nowrap font-mono text-[12.5px] font-semibold text-[var(--term-fg)]">
      {command}
      {args ? <span className="font-normal text-muted-foreground"> {args}</span> : null}
    </span>
    <span className="tool-head-right flex shrink-0 items-center gap-2.5 text-[11px]">
      {tag ? (
        <span className="tool-tag hidden font-mono text-[10.5px] text-muted-foreground/75 md:inline">{tag}</span>
      ) : null}
      <StatusInline state={state} errorText={errorText} />
      {canExpand ? (
        <ChevronDownIcon className="size-3 text-muted-foreground/60 transition-transform duration-200 group-data-[state=open]:rotate-180" strokeWidth={1.5} />
      ) : (
        <span className="w-3" />
      )}
    </span>
  </CollapsibleTrigger>
)

export type ToolBodyProps = ComponentProps<"div">

export const ToolBody = ({ className, ...props }: ToolBodyProps) => (
  <div
    className={cn(
      "term-body px-3 pb-2.5 pl-[34px] font-mono text-[11.5px] leading-[1.66] text-[var(--term-fg)]",
      className
    )}
    {...props}
  />
)

const TONE_CLASS: Record<OutputTone, string> = {
  normal: "text-foreground/90",
  dim: "text-muted-foreground/80",
  ok: "text-foreground",
  error: "text-destructive",
}

// 单色代码染色：统一用主题墨色，仅靠字重区分键名，不用多色语法高亮。
const TOKEN_CLASS: Record<JsonToken["kind"], string> = {
  key: "font-semibold text-foreground",
  string: "text-foreground/90",
  number: "text-foreground/85",
  literal: "text-foreground/85",
  punct: "text-muted-foreground/75",
}

function JsonLine({ line }: { line: string }) {
  const tokens = useMemo(() => tokenizeJsonLine(line), [line])
  return (
    <>
      {tokens.map((t, i) => (
        <span key={`${i}-${t.text}`} className={TOKEN_CLASS[t.kind]}>{t.text}</span>
      ))}
    </>
  )
}

export type ToolOutputProps = Omit<ComponentProps<"div">, "part"> & {
  toolPart: ToolPart
  expanded: boolean
}

export const ToolOutput = ({ toolPart: part, expanded, className, ...props }: ToolOutputProps) => {
  const parsed = useMemo(
    () => parseToolOutput(part),
    [part.state, part.output, part.errorText]
  )
  const running = isToolRunning(part.state)

  if (parsed.kind === "empty") {
    return (
      <ToolBody className={className} {...props}>
        <div className="truncate text-muted-foreground/80">
          {running ? (
            <>
              {runningStatusText(part.name)}
            </>
          ) : (
            "（无输出）"
          )}
        </div>
      </ToolBody>
    )
  }

  if (parsed.kind === "json") {
    return (
      <ToolBody className={className} {...props}>
        {expanded ? (
          <pre className="m-0 max-h-44 overflow-auto whitespace-pre font-mono text-[11.5px] leading-[1.62]">
            {parsed.pretty.split("\n").map((line, i) => (
              <div key={`l-${i}`}><JsonLine line={line} /></div>
            ))}
          </pre>
        ) : (
          <div className="truncate" title={parsed.compact}>
            <JsonLine line={parsed.compact} />
          </div>
        )}
      </ToolBody>
    )
  }

  return (
    <ToolBody className={className} {...props}>
      {expanded ? (
        <div className="max-h-44 overflow-y-auto">
          {parsed.lines.map((line, i) => (
            <div key={`r-${i}`} className={cn("truncate", TONE_CLASS[line.tone])} title={line.text}>
              {line.text}
            </div>
          ))}
        </div>
      ) : (
        <div className={cn("truncate", TONE_CLASS[parsed.tail.tone])} title={parsed.tail.text}>
          {parsed.tail.text}
        </div>
      )}
    </ToolBody>
  )
}

export type ToolInputProps = Omit<ComponentProps<"div">, "input"> & {
  toolName: string
  input: ToolPart["input"]
  full?: boolean
}

export const ToolInput = ({ toolName, input, full = false, className, ...props }: ToolInputProps) => {
  if (full) {
    if (input === undefined || input === null) return null
    const text = typeof input === "string" ? input : JSON.stringify(input, null, 2)
    if (!text || text === "{}") return null
    return (
      <div
        className={cn(
          "tool-input-pad tool-extra-input px-3 pb-2 font-mono text-[10.5px] leading-[1.6] text-muted-foreground",
          className
        )}
        {...props}
      >
        <div className="mb-0.5 text-[10px] text-muted-foreground/60">参数</div>
        <pre className="m-0 max-h-40 overflow-auto font-mono whitespace-pre">{text}</pre>
      </div>
    )
  }
  const text = formatInputEcho(toolName, input)
  if (!text) return null
  return (
    <div
      className={cn(
        "tool-input-pad tool-extra-input truncate px-3 pb-2.5 font-mono text-[10.5px] text-muted-foreground/80",
        className
      )}
      title={text}
      {...props}
    >
      <span className="text-muted-foreground/60">参数 </span>
      {text}
    </div>
  )
}
