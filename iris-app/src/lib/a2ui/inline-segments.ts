// 正文内联 <a2ui> 片段切分：纯函数、不依赖 React/DOM，也绝不调用 A2UI 编译器。
// preset_compact 只按标签边界折叠为占位片段；a2ui_responsive 拆出标签内 DSL 供隔离卡片编译。
import type { UiMode } from "./types.ts";

const OPEN_TAG = "<a2ui>";
const CLOSE_TAG = "</a2ui>";

/**
 * 正文片段：
 * - text：普通 Markdown 正文（代码围栏内容也完整保留在这里）；
 * - a2ui：dsl 为不含外层 `<a2ui>` / `</a2ui>` 标签的原始标签内文本；
 *   未闭合块带 `streaming`（true 表示流仍在进行、false 表示流已结束但未闭合）；
 * - collapsed：preset_compact 下收起的 A2UI 片段数（相邻片段合并计数）。
 */
export type InlineSegment =
  | { kind: "text"; text: string }
  | { kind: "a2ui"; dsl: string; streaming?: boolean }
  | { kind: "collapsed"; count: number };

type Interval = { start: number; end: number; fenced: boolean };

function pushInterval(list: Interval[], start: number, end: number, fenced: boolean): void {
  if (end <= start) return;
  const last = list[list.length - 1];
  if (last && last.fenced === fenced && last.end === start) {
    last.end = end;
  } else {
    list.push({ start, end, fenced });
  }
}

/** 把全文按 ``` / ~~~ 代码围栏切为「围栏内」与「围栏外」连续区间（围栏定界行归入围栏内）。 */
function computeIntervals(text: string): Interval[] {
  const intervals: Interval[] = [];
  let open: { ch: "`" | "~"; len: number } | null = null;
  let pos = 0;
  while (pos < text.length) {
    const nl = text.indexOf("\n", pos);
    const lineEnd = nl === -1 ? text.length : nl + 1;
    const rawLine = text.slice(pos, lineEnd).replace(/\r?\n$/, "");
    const match = /^ {0,3}(`{3,}|~{3,})(.*)$/.exec(rawLine);
    let inFence = Boolean(open);
    if (open) {
      if (
        match &&
        match[1][0] === open.ch &&
        match[1].length >= open.len &&
        match[2].trim() === ""
      ) {
        open = null;
      }
    } else if (match) {
      open = { ch: match[1][0] as "`" | "~", len: match[1].length };
      inFence = true;
    }
    pushInterval(intervals, pos, lineEnd, inFence);
    pos = lineEnd;
  }
  return intervals;
}

function runContaining(intervals: Interval[], pos: number): Interval | undefined {
  for (const run of intervals) {
    if (pos >= run.start && pos < run.end) return run;
    if (run.start > pos) break;
  }
  return undefined;
}

/** 在代码围栏外查找 `from` 之后的闭合标签；找不到返回 -1。 */
function findCloseOutsideFences(text: string, from: number, intervals: Interval[]): number {
  for (const run of intervals) {
    if (run.fenced || run.end <= from) continue;
    const idx = text.indexOf(CLOSE_TAG, Math.max(from, run.start));
    if (idx !== -1 && idx + CLOSE_TAG.length <= run.end) return idx;
  }
  return -1;
}

/** 流式末尾正在输出的半个开标签长度（`<` 到 `<a2ui`，长度 1..5），无则 0。 */
function trailingOpenTagPrefixLength(text: string): number {
  const maxLen = Math.min(OPEN_TAG.length - 1, text.length);
  for (let len = maxLen; len >= 1; len -= 1) {
    if (text.endsWith(OPEN_TAG.slice(0, len))) return len;
  }
  return 0;
}

/**
 * 切分正文中的 `<a2ui>` 块：
 * - 代码围栏（``` 与 ~~~）内的 `<a2ui>` 是普通示例代码，原样保留在 text 中；
 * - finalize=false（流式中）时，全文末尾小于 `<a2ui>` 的前缀先 hold 住不输出为普通文本，
 *   下一轮传入更长全文时会自动恢复或成为真正的标签；
 * - 未闭合 `<a2ui>` 吞并其后全部文本作为 dsl，绝不把半截标签或 DSL 裸露到正文；
 * - preset_compact 不编译任何 DSL，闭合与未闭合块一律转为 collapsed 占位片段。
 */
export function splitInlineA2ui(
  text: string,
  mode: UiMode,
  finalize = true
): InlineSegment[] {
  if (!text) return [];
  const intervals = computeIntervals(text);
  const out: InlineSegment[] = [];

  const pushText = (value: string) => {
    if (!value) return;
    const last = out[out.length - 1];
    if (last && last.kind === "text") {
      last.text += value;
    } else {
      out.push({ kind: "text", text: value });
    }
  };

  const pushCollapsed = () => {
    const last = out[out.length - 1];
    if (last && last.kind === "collapsed") {
      last.count += 1;
    } else {
      out.push({ kind: "collapsed", count: 1 });
    }
  };

  let pos = 0;
  while (pos < text.length) {
    const run = runContaining(intervals, pos);
    if (!run) {
      pushText(text.slice(pos));
      break;
    }
    if (run.fenced) {
      pushText(text.slice(pos, run.end));
      pos = run.end;
      continue;
    }

    const openIdx = text.indexOf(OPEN_TAG, pos);
    const hasOpenInRun = openIdx !== -1 && openIdx + OPEN_TAG.length <= run.end;
    if (!hasOpenInRun) {
      let sliceEnd = run.end;
      if (!finalize && run.end === text.length) {
        sliceEnd -= trailingOpenTagPrefixLength(text.slice(pos, run.end));
      }
      pushText(text.slice(pos, sliceEnd));
      pos = run.end;
      continue;
    }

    pushText(text.slice(pos, openIdx));
    const contentStart = openIdx + OPEN_TAG.length;
    const closeIdx = findCloseOutsideFences(text, contentStart, intervals);
    if (closeIdx === -1) {
      if (mode === "preset_compact") {
        pushCollapsed();
      } else {
        out.push({ kind: "a2ui", dsl: text.slice(contentStart), streaming: !finalize });
      }
      break;
    }

    if (mode === "preset_compact") {
      pushCollapsed();
    } else {
      out.push({ kind: "a2ui", dsl: text.slice(contentStart, closeIdx) });
    }
    pos = closeIdx + CLOSE_TAG.length;
  }

  return out;
}
