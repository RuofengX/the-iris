#!/usr/bin/env python3
"""生成桌面端品牌图标与前端自带 Noto 字体（一次性构建工具，产物随仓库分发）。

用法（隔离依赖，无需污染系统环境）：
    uv run --with fonttools --with brotli --with pillow python3 scripts/build-brand-assets.py

为什么不复用现成工具：
- Tauri 自带 `tauri icon` 只按单张位图导出多尺寸图标，不会同步前端 `IrisMark`（三圈虹膜）矢量源；
  这里直接用 Pillow 按 `iris-mark.tsx` 的几何参数（外环 r26/线宽3/50% 透明、中环 r16/线宽3、中心 r6）超采样绘制。
- 字体子集化与 woff2 压缩直接调用 Google fontTools + brotli 官方实现，不手搓字体格式。
  字体来源为宿主系统已安装的 Google 官方 Noto Sans（OFL-1.1 开源许可），分发时附 OFL.txt。
"""

from __future__ import annotations

import io
import os
import sys
import urllib.request
from pathlib import Path

from fontTools.subset import Options, Subsetter
from fontTools.ttLib import TTFont, TTCollection
from PIL import Image, ImageDraw

ROOT = Path(__file__).resolve().parent.parent
ICON_DIR = ROOT / "crates" / "desktop" / "icons"
FONT_DIR = ROOT / "iris-app" / "src" / "assets" / "fonts"

# 与 iris-app/src/components/iris-mark.tsx、index.html favicon 完全一致
BRAND_RGB = (23, 93, 204)  # #175dcc

FONT_SOURCES = {
    "latin": Path("/run/host/usr/share/fonts/google-noto-vf/NotoSans[wght].ttf"),
    "mono": Path("/run/host/usr/share/fonts/google-noto-vf/NotoSansMono[wght].ttf"),
    "cjk_ttc": Path("/run/host/usr/share/fonts/google-noto-sans-cjk-vf-fonts/NotoSansCJK-VF.ttc"),
    "emoji_colr": Path("/run/host/usr/share/fonts/google-noto-color-emoji-fonts/Noto-COLRv1.ttf"),
    # 官方最新版下载地址（如官方仓库调整目录可更新此处；不可达时回退上面的系统字体）
    "emoji_url": "https://raw.githubusercontent.com/googlefonts/noto-emoji/main/2D/fonts/Noto-COLRv1.ttf",
}

LATIN_RANGES = (
    "U+0000-00FF,U+0131,U+0152-0153,U+02BB-02BC,U+02C6,U+02DA,U+02DC,"
    "U+0304,U+0308,U+0329,U+2000-206F,U+20AC,U+2122,U+2191,U+2193,U+2212,U+2215,U+FEFF,U+FFFD"
)


def build_mark(size: int) -> Image.Image:
    ss = size * 8  # 8x 超采样保证小尺寸圆环边缘锐利
    scale = ss / 64.0
    base = Image.new("RGBA", (ss, ss), (0, 0, 0, 0))

    def ring_layer(r: float, w: float, alpha: int) -> Image.Image:
        layer = Image.new("RGBA", (ss, ss), (0, 0, 0, 0))
        d = ImageDraw.Draw(layer)
        outer, inner = (r + w / 2) * scale, (r - w / 2) * scale
        c = 32 * scale
        d.ellipse([c - outer, c - outer, c + outer, c + outer], fill=(*BRAND_RGB, alpha))
        cut = Image.new("L", (ss, ss), 0)
        dc = ImageDraw.Draw(cut)
        dc.ellipse([c - inner, c - inner, c + inner, c + inner], fill=255)
        # 把内圆区域 alpha 清零
        alpha_band = layer.getchannel("A").point(lambda a: a)
        from PIL import ImageChops
        alpha_band = ImageChops.subtract(alpha_band, cut)
        layer.putalpha(alpha_band)
        return layer

    base = Image.alpha_composite(base, ring_layer(26, 3, 128))
    base = Image.alpha_composite(base, ring_layer(16, 3, 255))
    d = ImageDraw.Draw(base)
    c = 32 * scale
    r6 = 6 * scale
    d.ellipse([c - r6, c - r6, c + r6, c + r6], fill=(*BRAND_RGB, 255))
    return base.resize((size, size), Image.Resampling.LANCZOS)


def build_app_icon(size: int) -> Image.Image:
    """桌面图标：品牌蓝圆角矩形底色 + 白色虹膜三圈环（深色任务栏上清晰可辨）。"""
    ss = size * 8
    canvas = Image.new("RGBA", (ss, ss), (0, 0, 0, 0))
    draw = ImageDraw.Draw(canvas)
    draw.rounded_rectangle(
        [0, 0, ss - 1, ss - 1],
        radius=int(ss * 0.22),
        fill=(*BRAND_RGB, 255),
    )
    # 内部白色虹膜环（外环 55% 透明、内环实白、中心实心圆点），安全边距 20%
    from PIL import ImageChops
    pad = int(ss * 0.20)
    inner_span = ss - 2 * pad
    scale = inner_span / 64.0
    c = pad + 32 * scale

    def ring(r: float, w: float, alpha: int) -> Image.Image:
        layer = Image.new("RGBA", (ss, ss), (0, 0, 0, 0))
        d = ImageDraw.Draw(layer)
        outer, inner = (r + w / 2) * scale, (r - w / 2) * scale
        d.ellipse([c - outer, c - outer, c + outer, c + outer], fill=(255, 255, 255, alpha))
        cut = Image.new("L", (ss, ss), 0)
        dc = ImageDraw.Draw(cut)
        dc.ellipse([c - inner, c - inner, c + inner, c + inner], fill=255)
        alpha_band = ImageChops.subtract(layer.getchannel("A"), cut)
        layer.putalpha(alpha_band)
        return layer

    canvas = Image.alpha_composite(canvas, ring(26, 3.2, 140))
    canvas = Image.alpha_composite(canvas, ring(16, 3.2, 255))
    d2 = ImageDraw.Draw(canvas)
    r6 = 6 * scale
    d2.ellipse([c - r6, c - r6, c + r6, c + r6], fill=(255, 255, 255, 255))
    return canvas.resize((size, size), Image.Resampling.LANCZOS)


def generate_icons() -> None:
    ICON_DIR.mkdir(parents=True, exist_ok=True)
    for name, size in [
        ("32x32.png", 32),
        ("64x64.png", 64),
        ("128x128.png", 128),
        ("128x128@2x.png", 256),
        ("icon.png", 512),
    ]:
        build_app_icon(size).save(ICON_DIR / name, format="PNG", optimize=True)
        print("icon:", name, size)

    # Windows 多尺寸 ICO
    ico_src = build_app_icon(256)
    ico_src.save(
        ICON_DIR / "icon.ico",
        format="ICO",
        sizes=[(16, 16), (24, 24), (32, 32), (48, 48), (64, 64), (128, 128), (256, 256)],
    )
    print("icon: icon.ico")

    # macOS ICNS（Pillow 原生编码 PNG 型 ICNS 成员）
    icns_src = build_app_icon(1024)
    icns_src.save(ICON_DIR / "icon.icns", format="ICNS")
    print("icon: icon.icns")


def gb2312_charset() -> str:
    chars = set()
    # GB2312 全部 94x94 码位：含全部 6763 个国标汉字、全角符号、制表符与序号
    for hi in range(0xA1, 0xF8):
        for lo in range(0xA1, 0xFF):
            try:
                ch = bytes([hi, lo]).decode("gb2312")
                if len(ch) == 1:
                    chars.add(ch)
            except UnicodeDecodeError:
                continue
    # 额外常用中文标点、引号、破折号与常用符号
    extra = "，。！？；：“”‘’（）【】《》、—…·￥「」『』〔〕〈〉～％＃＠＆＊＋－＝／＼｜＿～±×÷≈≠≤≥℃→←↑↓①②③④⑤⑥⑦⑧⑨⑩✓✔✕✖"
    chars.update(extra)
    chars.update(chr(c) for c in range(0x20, 0x7F))
    return "".join(sorted(chars))


def subset_font_object(font: TTFont, text: str, unicodes: list[int] | None = None) -> TTFont:
    opts = Options()
    opts.flavor = "woff2"
    opts.layout_features = ["*"]
    opts.name_IDs = ["*"]
    opts.name_languages = ["*"]
    opts.name_legacy = True
    opts.notdef_glyph = True
    opts.notdef_outline = True
    opts.recommended_glyphs = True
    opts.hinting = True
    opts.desubroutinize = False
    sub = Subsetter(options=opts)
    if unicodes is not None:
        sub.populate(text=text, unicodes=unicodes)
    else:
        sub.populate(text=text)
    sub.subset(font)
    return font


def save_woff2(font: TTFont, out_path: Path) -> int:
    font.flavor = "woff2"
    out_path.parent.mkdir(parents=True, exist_ok=True)
    font.save(str(out_path))
    size_kb = out_path.stat().st_size // 1024
    print(f"font: {out_path.name} -> {size_kb} KiB")
    return out_path.stat().st_size


def generate_fonts() -> None:
    FONT_DIR.mkdir(parents=True, exist_ok=True)

    # 1. Latin Noto Sans 可变字重（wght 100-900 全保留）
    lat = TTFont(str(FONT_SOURCES["latin"]))
    latin_codes = []
    for part in LATIN_RANGES.split(","):
        part = part.strip()
        if "-" in part:
            a, b = part[2:].split("-")
            latin_codes.extend(range(int(a, 16), int(b, 16) + 1))
        else:
            latin_codes.append(int(part[2:], 16))
    save_woff2(subset_font_object(lat, text="", unicodes=latin_codes), FONT_DIR / "noto-sans-latin.woff2")

    # 2. Mono Noto Sans Mono 可变字重（Latin）
    mono = TTFont(str(FONT_SOURCES["mono"]))
    save_woff2(subset_font_object(mono, text="", unicodes=latin_codes), FONT_DIR / "noto-sans-mono-latin.woff2")

    # 3. CJK SC：从可变 TTC 的 SC（索引 2）实例化常用字重 400/500/700 静态子集（比整个 VF 子集更小且渲染最快）
    from fontTools.varLib import instancer
    charset_text = gb2312_charset()
    # 只保留 CJK 区间相关字形参与子集，先子集化再实例化字重，避免对全量 6 万字形做实例化
    ttc = TTCollection(str(FONT_SOURCES["cjk_ttc"]))
    font = ttc.fonts[2]  # Noto Sans CJK SC
    subset = subset_font_object(font, text=charset_text, unicodes=None)
    for weight in (400, 500, 700):
        instance = instancer.instantiateVariableFont(subset, {"wght": weight}, inplace=False, optimize=True)
        out = FONT_DIR / f"noto-sans-sc-{weight}.woff2"
        size = save_woff2(instance, out)
        print(f"   CJK {weight} size = {size/1024/1024:.2f} MiB")
        instance.close()
    subset.close()
    ttc.close()

    # 4. 彩色 Emoji：优先取 Google 官方最新 Noto-COLRv1.ttf（缓存于临时目录），不可达时回退本机系统字体。
    # 不做字形子集化（Subsetter 会裁剪 GSUB ccmp 的多码点连字规则导致组合 emoji 拆散），直接全量转 woff2（约 1.9 MiB）。
    cache_ttf = Path(os.environ.get("TMPDIR") or "/tmp") / "iris-Noto-COLRv1-latest.ttf"
    if not cache_ttf.exists():
        try:
            proxy = os.environ.get("https_proxy") or os.environ.get("http_proxy")
            handlers = [urllib.request.ProxyHandler({"http": proxy, "https": proxy})] if proxy else []
            opener = urllib.request.build_opener(*handlers)
            data = opener.open(FONT_SOURCES["emoji_url"], timeout=120).read()
            if len(data) > 1024 * 1024:
                cache_ttf.write_bytes(data)
        except Exception as exc:
            print(f"font: 官方最新彩色 emoji 下载失败（{exc}），回退本机系统字体", file=sys.stderr)
    emoji_path = cache_ttf if cache_ttf.exists() else FONT_SOURCES["emoji_colr"]
    emoji = TTFont(str(emoji_path))
    save_woff2(emoji, FONT_DIR / "noto-color-emoji.woff2")

    # OFL-1.1 许可证随字体一起分发（优先拉取官方文本；网络不可达时写本地说明）
    ofl_path = FONT_DIR / "OFL.txt"
    if not ofl_path.exists():
        url = "https://raw.githubusercontent.com/notofonts/noto-cjk/main/Sans/LICENSE"
        try:
            proxy = os.environ.get("https_proxy") or os.environ.get("http_proxy") or "http://127.0.0.1:7890"
            opener = urllib.request.build_opener(
                urllib.request.ProxyHandler({"http": proxy, "https": proxy})
            )
            text = opener.open(url, timeout=15).read().decode("utf-8")
            if "SIL OPEN FONT LICENSE" in text:
                ofl_path.write_text(text, encoding="utf-8")
                print("font: OFL.txt downloaded")
        except Exception as exc:
            print(f"font: OFL 自动下载未完成（{exc}），请手动补充 OFL.txt", file=sys.stderr)


if __name__ == "__main__":
    generate_icons()
    generate_fonts()
