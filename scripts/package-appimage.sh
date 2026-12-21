#!/usr/bin/env bash
# 在 nix 环境里打 Linux AppImage（`crates/desktop` 的 Tauri 壳）。
#
# 为什么不直接 `cargo tauri build --bundles appimage`：
# linuxdeploy 的 gtk 插件假设 Linux 发行版的标准布局，在 nix devShell 里会踩四处坑，
# 这里逐条绕开：
#   1. `gio-2.0.pc` 的 `schemasdir` 指向的目录里没有 gschema XML（nix 把它们放在各包
#      `share/gsettings-schemas/<pkg>/` 下）→ 收集到临时目录，改 .pc 指过去。
#   2. `/usr/lib/gtk-3.0` 等目录是指向只读 nix store 的符号链接，linuxdeploy 会把符号
#      链接原样拷进 AppDir，之后写 immodules.cache 撞只读 → 真实拷一份到可写目录，
#      让 .pc 的 libdir 指过去。
#   3. glib 自带 `libgobject-*.so.*-gdb.py`，匹配 linuxdeploy 的 `libgobject-*.so*` 通配
#      后被当 ELF 解析而崩溃 → 拷贝时跳过 `*.py`。
#   4. linuxdeploy 漏收集了一批系统库（nix 的 RUNPATH 让它以为系统会提供）→ 生成一份
#      临时的 `bundle.appimage.files` 配置把这些库塞进 AppDir 的 `usr/lib`。
# 另外必须在 FHS 环境里跑（`/usr/lib` 是标准布局）；devShell 里直接跑会找不到
# libfribidi 等库。
#
# 用法：仓库根下 `bash scripts/package-appimage.sh`（需要 nix 与网络）。
# 产物：`$CARGO_TARGET_DIR/release/bundle/appimage/Iris_*.AppImage`。
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
REPO="$PWD"

# 用真实的 /tmp：终端把 $TMPDIR 指向每轮会删掉的目录，FHS 里看不到它。
TMP="$(mktemp -d /tmp/iris-pkg.XXXXXX)"
trap 'rm -rf "$TMP"' EXIT

# ---- 1. FHS 环境：/usr/lib 是标准布局，GTK / WebKitGTK 的依赖都在预期位置 ----
cat > "$TMP/fhs.nix" <<'NIX'
let
  pkgs = import <nixpkgs> { };
  os-release = pkgs.runCommand "os-release-for-fhs" { } ''
    mkdir -p $out/etc
    cat > $out/etc/os-release <<'RELEASE'
NAME="Iris build (nix FHS)"
ID=fedora
VERSION_ID=44
VERSION="44"
RELEASE
  '';
in
pkgs.buildFHSEnv {
  name = "tauri-appimage-fhs";
  targetPkgs = pkgs: with pkgs; [
    pkg-config gtk3 gtk3.dev webkitgtk_4_1 webkitgtk_4_1.dev libsoup_3 libsoup_3.dev
    librsvg patchelf fuse glib glib.dev gdk-pixbuf pango cairo at-spi2-core libepoxy
    fribidi harfbuzz fontconfig wayland libx11 libxcb expat libgpg-error libgbm libdrm
    zlib freetype cargo rustc rustfmt gcc nodejs_22 bash coreutils findutils gnutar gzip
    glibc os-release
    # WebKitGTK 的传递依赖（linuxdeploy 收集依赖时会找）
    gmp nettle gnutls libgcrypt libsecret libtasn1 libunistring libidn2 libpsl sqlite
    libpng libjpeg libtiff libwebp libxml2 libxslt icu libseccomp libxkbcommon libxi
    libxrandr libxfixes libxdamage libxext libxrender libxtst libxcomposite libxinerama
    libxcursor libnotify libgudev libopus libvorbis libtheora libogg libsndfile alsa-lib
    pipewire libva libvpx libavif libaom xdg-dbus-proxy libmanette
  ];
  runScript = "bash";
}
NIX
FHS="$(nix-build "$TMP/fhs.nix" -o "$TMP/result" --no-out-link)"

# ---- 2. FHS 里执行的打包脚本 ----
cat > "$TMP/inner.sh" <<'INNER'
#!/usr/bin/env bash
# 在 FHS 环境里跑：修 .pc 指向、收集 schema，然后调 cargo tauri build 生成 AppDir。
set -euo pipefail
REPO="$1"
STAGE=/tmp/iris-fhs-stage
SC=/tmp/iris-schemas
PCV=/tmp/iris-pcov
rm -rf "$STAGE" "$SC" "$PCV"
mkdir -p "$STAGE/gtk-3.0" "$STAGE/gdk-pixbuf-2.0" "$STAGE/glib" "$SC" "$PCV"

copy_real() {  # 真实拷贝（解开符号链接），跳过 *.py（-gdb.py 会被 linuxdeploy 当 ELF）
  cp -rL "$1"/. "$2"/ 2>/dev/null || true
  find "$2" -name '*.py' -delete 2>/dev/null || true
  chmod -R u+w "$2"
}
copy_real /usr/lib/gtk-3.0 "$STAGE/gtk-3.0"
copy_real /usr/lib/gdk-pixbuf-2.0 "$STAGE/gdk-pixbuf-2.0"
for f in /usr/lib/libglib-2.0.so* /usr/lib/libgobject-2.0.so* /usr/lib/libgio-2.0.so* \
         /usr/lib/libgmodule-2.0.so*; do
  case "$f" in *.py) continue ;; esac
  [ -e "$f" ] && cp -L "$f" "$STAGE/glib/" 2>/dev/null || true
done
chmod -R u+w "$STAGE/glib"
for d in /nix/store/*/share/gsettings-schemas/*/glib-2.0/schemas; do
  cp -n "$d"/*.xml "$SC/" 2>/dev/null || true
done

PKGCFG="$(pkg-config --variable=pcfiledir gio-2.0)"
sed -e "s|^prefix=.*|prefix=$STAGE|" -e "s|^libdir=.*|libdir=$STAGE/glib|" \
    -e "s|^schemasdir=.*|schemasdir=$SC|" "$PKGCFG/gio-2.0.pc" > "$PCV/gio-2.0.pc"
sed -e "s|^prefix=.*|prefix=$STAGE|" -e "s|^libdir=.*|libdir=$STAGE/glib|" \
    "$PKGCFG/glib-2.0.pc" > "$PCV/glib-2.0.pc"
sed -e "s|^prefix=.*|prefix=$STAGE|" -e "s|^libdir=.*|libdir=$STAGE/glib|" \
    "$PKGCFG/gobject-2.0.pc" > "$PCV/gobject-2.0.pc" 2>/dev/null || true
sed -e "s|^prefix=.*|prefix=$STAGE|" -e "s|^libdir=.*|libdir=$STAGE/glib|" \
    "$PKGCFG/gmodule-2.0.pc" > "$PCV/gmodule-2.0.pc" 2>/dev/null || true

GTKPC="$(pkg-config --variable=pcfiledir gtk+-3.0)/gtk+-3.0.pc"
sed -e "s|^prefix=.*|prefix=$STAGE|" -e "s|^libdir=.*|libdir=$STAGE|" \
    -e "s|^gtk_binary_version=.*|gtk_binary_version=3.0.0|" \
    "$GTKPC" > "$PCV/gtk+-3.0.pc"

PIXBUFPC="$(pkg-config --variable=pcfiledir gdk-pixbuf-2.0)/gdk-pixbuf-2.0.pc"
sed -e "s|^prefix=.*|prefix=/usr|" \
    -e "s|^gdk_pixbuf_binarydir=.*|gdk_pixbuf_binarydir=$STAGE/gdk-pixbuf-2.0/2.10.0|" \
    -e "s|^gdk_pixbuf_moduledir=.*|gdk_pixbuf_moduledir=$STAGE/gdk-pixbuf-2.0/2.10.0/loaders|" \
    -e "s|^gdk_pixbuf_cache_file=.*|gdk_pixbuf_cache_file=$STAGE/gdk-pixbuf-2.0/2.10.0/loaders.cache|" \
    "$PIXBUFPC" > "$PCV/gdk-pixbuf-2.0.pc"
export PKG_CONFIG_PATH="$PCV:${PKG_CONFIG_PATH:-}"

export APPIMAGE_EXTRACT_AND_RUN=1 LD_GTK_LIBRARY_PATH=/usr/lib
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/Coding/iris-shared-target}"
cd "$REPO/crates/desktop"
# linuxdeploy 可能在收集依赖时失败，但 AppDir 已经生成好了，所以不因它退出。
cargo tauri build --bundles appimage || true

INNER
chmod +x "$TMP/inner.sh"

# 输出写日志再打印：`cargo tauri build` 的输出很长，直接接 tail 会和 pipefail 打架。
LOG="$TMP/build.log"
"$FHS/bin/tauri-appimage-fhs" -c "bash '$TMP/inner.sh' '$REPO'" > "$LOG" 2>&1 || {
  tail -40 "$LOG"
  exit 1
}

APPDIR="${CARGO_TARGET_DIR:-$HOME/Coding/iris-shared-target}/release/bundle/appimage/Iris.AppDir"
[ -d "$APPDIR" ] || { echo "AppDir 不存在：$APPDIR（打包日志见 $LOG）"; exit 1; }

# linuxdeploy 在 nix 下漏收集一批系统库（nix 的 RUNPATH 让它以为系统会提供）。
# 在 devShell（不是 FHS）里用 ldd 扫出缺的库，从 nix store 拷进 AppDir/usr/lib。
LIBDIR="$APPDIR/usr/lib"
for round in 1 2 3; do
  miss="$(LD_LIBRARY_PATH="$LIBDIR" ldd "$APPDIR/usr/bin/iris-desktop" 2>/dev/null \
          | grep 'not found' | awk '{print $1}' | sort -u || true)"
  [ -z "$miss" ] && break
  changed=0
  for n in $miss; do
    p="$(find /nix/store -maxdepth 5 -name "$n" -print -quit 2>/dev/null || true)"
    if [ -n "$p" ]; then cp -L "$p" "$LIBDIR/" && changed=1; fi
  done
  [ "$changed" = 1 ] || break
done
chmod -R a+rX "$APPDIR" 2>/dev/null || true
chmod a+rx "$APPDIR/AppRun" "$APPDIR/usr/bin/iris-desktop" 2>/dev/null || true

# 用 Tauri 缓存的 appimage 插件把补全的 AppDir 重新打成 AppImage。
PLUGIN="$HOME/.cache/tauri/linuxdeploy-plugin-appimage.AppImage"
OUT="$(dirname "$APPDIR")/Iris_0.1.0_amd64.AppImage"
rm -f "$OUT"
(cd "$(dirname "$APPDIR")" && OUTPUT="$(basename "$OUT")" APPIMAGE_EXTRACT_AND_RUN=1 "$PLUGIN" --appdir "$APPDIR" 2>&1 | tail -2)
ls -la "$OUT"
