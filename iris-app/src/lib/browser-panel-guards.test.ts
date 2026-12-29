import assert from "node:assert/strict"
import test from "node:test"
import {
  canUseBrowserChrome,
  computeBrowserViewport,
  normalizeDeviceScaleFactor,
} from "./browser-panel-guards.ts"

test("canUseBrowserChrome：锁定态禁止标签与地址栏，解锁态放开", () => {
  assert.equal(canUseBrowserChrome("locked"), false)
  assert.equal(canUseBrowserChrome("unlocked"), true)
  assert.equal(canUseBrowserChrome(""), false)
})

test("computeBrowserViewport：填满窗口时用面板真实 CSS 尺寸与真实 DPR 算物理分辨率", () => {
  const v = computeBrowserViewport(1720.4, 940.2, false, 1.5)
  assert.equal(v.width, 1720)
  assert.equal(v.height, 940)
  assert.equal(v.scaleFactor, 1.5)
  assert.equal(v.physicalWidth, 2580)
  assert.equal(v.physicalHeight, 1410)
})

test("computeBrowserViewport：16:9 模式按比例内接且保持真实像素密度", () => {
  const wide = computeBrowserViewport(2000, 800, true, 2)
  assert.equal(wide.height, 800)
  assert.equal(wide.width, Math.round((800 * 16) / 9))
  assert.equal(wide.physicalHeight, 1600)
  const tall = computeBrowserViewport(800, 2000, true, 2)
  assert.equal(tall.width, 800)
  assert.equal(tall.height, Math.round((800 * 9) / 16))
})

test("normalizeDeviceScaleFactor：非法值回退 1，异常大值限到 4", () => {
  assert.equal(normalizeDeviceScaleFactor(0), 1)
  assert.equal(normalizeDeviceScaleFactor(Number.NaN), 1)
  assert.equal(normalizeDeviceScaleFactor(12), 4)
  assert.equal(normalizeDeviceScaleFactor(0.2), 0.5)
})
