// 定稿灯膜与背景波点参数（单色明暗、慢呼吸；深冷 #6ec6ff / 浅暖 #ffbe7a）。
export type GlowConfig = {
  darkColor: string
  lightColor: string
  outerEnabled: boolean
  outerOpacity: number
  outerWidth: number
  outerBlur: number
  innerEnabled: boolean
  innerOpacity: number
  innerWidth: number
  innerBlur: number
  edgeLineEnabled: boolean
  edgeLineOpacity: number
  breatheAmount: number
  flowSpeed: number
  bgDotsEnabled: boolean
  bgDotsOpacity: number
  bgGlowEnabled: boolean
  bgGlowStrength: number
  bgGlowRadius: number
}

export const GLOW_CONFIG: GlowConfig = {
  darkColor: "#6ec6ff",
  lightColor: "#ffbe7a",
  outerEnabled: true, outerOpacity: 0.28, outerWidth: 32, outerBlur: 28,
  innerEnabled: true, innerOpacity: 0.15, innerWidth: 13, innerBlur: 12,
  edgeLineEnabled: true, edgeLineOpacity: 0.24,
  breatheAmount: 0.18, flowSpeed: 0.7,
  bgDotsEnabled: true, bgDotsOpacity: 0.8,
  bgGlowEnabled: true, bgGlowStrength: 0.24, bgGlowRadius: 180,
}
