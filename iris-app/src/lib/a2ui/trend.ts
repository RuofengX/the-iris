// 纯几何计算工具：Trend SVG 坐标映射与 Split 比例归一化，无副作用、可独立单测。

export interface TrendPoint {
  x: number;
  y: number;
  value: number;
}

export interface TrendBar {
  x: number;
  y: number;
  width: number;
  height: number;
  value: number;
}

export interface TrendGeometry {
  points: TrendPoint[];
  polyline: string;
  bars: TrendBar[];
  baselineY: number;
  gridY: number[];
  min: number;
  max: number;
}

export const TREND_WIDTH = 240;
export const TREND_HEIGHT = 72;

/**
 * 计算折线 / 柱状微图坐标：过滤非有限数值，截取末尾 maxPoints 个点，
 * 单点与恒定值序列自动展开值域避免除零。基线取 min(0, min) 与 max(0, max) 的零轴（若数据全正/全负）。
 */
export function computeTrendGeometry(
  rawPoints: readonly number[] | undefined,
  kind: "line" | "bar" = "line",
  maxPoints?: number,
  width: number = TREND_WIDTH,
  height: number = TREND_HEIGHT,
  padding = 6
): TrendGeometry {
  const finite = (rawPoints ?? []).filter((v) => typeof v === "number" && Number.isFinite(v));
  const cap =
    maxPoints !== undefined && Number.isFinite(maxPoints) && maxPoints > 0
      ? Math.max(1, Math.floor(maxPoints))
      : finite.length;
  const values = cap < finite.length ? finite.slice(finite.length - cap) : finite.slice();

  const innerW = Math.max(1, width - padding * 2);
  const innerH = Math.max(1, height - padding * 2);

  if (values.length === 0) {
    return {
      points: [],
      polyline: "",
      bars: [],
      baselineY: height - padding,
      gridY: [padding, height / 2, height - padding],
      min: 0,
      max: 0,
    };
  }

  let min = Math.min(...values);
  let max = Math.max(...values);
  // 跨零数据保留 0 轴，让正负柱都有清晰基线。
  if (min > 0 && min < max * 0.2) min = 0;
  if (max < 0 && max > min * 0.2) max = 0;
  if (min === max) {
    min -= 1;
    max += 1;
  }

  const span = max - min;
  const yOf = (v: number) => height - padding - ((v - min) / span) * innerH;

  const points: TrendPoint[] = values.map((value, index) => ({
    x:
      values.length === 1
        ? width / 2
        : padding + (index / (values.length - 1)) * innerW,
    y: yOf(value),
    value,
  }));

  const polyline = points.map((p) => `${round2(p.x)},${round2(p.y)}`).join(" ");

  const slot = innerW / values.length;
  const barWidth = Math.max(1, slot * 0.64);
  const anchorY = min >= 0 ? height - padding : max <= 0 ? padding : yOf(0);
  const bars: TrendBar[] = values.map((value, index) => {
    const yValue = yOf(value);
    return {
      x: padding + index * slot + (slot - barWidth) / 2,
      y: Math.min(yValue, anchorY),
      width: barWidth,
      height: Math.max(1, Math.abs(yValue - anchorY)),
      value,
    };
  });

  return {
    points,
    polyline,
    bars,
    baselineY: anchorY,
    gridY: [padding, padding + innerH / 2, height - padding],
    min,
    max,
  };
}

function round2(n: number): number {
  return Math.round(n * 100) / 100;
}

export function splitDataPath(componentId: string): string {
  const escaped = componentId.replace(/~/g, "~0").replace(/\//g, "~1");
  return `/_host/splits/${escaped}`;
}

/**
 * 把外部 sizes 归一化为 length 个正比例且总和为 100 的数组；非法或长度不符时返回等分。
 */
export function normalizeSplitSizes(sizes: unknown, count: number): number[] {
  const n = Math.max(1, Math.floor(count));
  const fallback = Array.from({ length: n }, () => round2(100 / n));
  if (!Array.isArray(sizes) || sizes.length !== n) {
    return fallback;
  }
  const nums = sizes.map((v) => (typeof v === "number" && Number.isFinite(v) && v > 0 ? v : 0));
  const sum = nums.reduce((acc, v) => acc + v, 0);
  if (sum <= 0) {
    return fallback;
  }
  const scaled = nums.map((v) => (v / sum) * 100);
  const rounded = scaled.map((v) => round2(v));
  const drift = round2(100 - rounded.reduce((a, b) => a + b, 0));
  rounded[rounded.length - 1] = round2((rounded[rounded.length - 1] ?? 0) + drift);
  return rounded;
}

export function sizesToLayout(
  panelIds: readonly string[],
  sizes: readonly number[]
): Record<string, number> {
  const layout: Record<string, number> = {};
  panelIds.forEach((id, index) => {
    layout[id] = sizes[index] ?? 100 / Math.max(1, panelIds.length);
  });
  return layout;
}
