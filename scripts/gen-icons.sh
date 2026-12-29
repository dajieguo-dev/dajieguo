#!/usr/bin/env bash
# 由 assets/icons/icon.svg 生成所有用到的图标（改了 SVG 之后运行一次，生成的文件要一起提交）：
#   assets/icons/icon.icns       macOS 应用图标（package.sh 放进 .app）
#   assets/icons/icon-256.png    应用里「关于」页的大图标（编进程序）
#   assets/icons/icon.ico        Windows 的程序图标与安装包图标（build.rs 嵌进 exe）
#   assets/icons/png/icon-<尺寸>.png  Linux 的桌面图标（打进 tar.gz 与 deb 的 hicolor 目录）
#   --site-dir <目录>            可选：同时把官网图标（icon.svg、icon-512.png、favicon-32.png）写到 <目录>/assets/
# 需要 rsvg-convert（brew install librsvg）和 iconutil（macOS 自带）。
set -euo pipefail
# shellcheck source=lib/common.sh
source "$(dirname "$0")/lib/common.sh"

site_dir=""
while [ $# -gt 0 ]; do
  case "$1" in
    --site-dir)
      site_dir="${2:?--site-dir 需要目录}"
      shift
      ;;
    -h | --help)
      sed -n '2,/^set -/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *) die "未知参数：${1}（试试 --help）" ;;
  esac
  shift
done

need rsvg-convert "brew install librsvg"
need iconutil

svg="$ROOT/assets/icons/icon.svg"
[ -f "$svg" ] || die "找不到 ${svg}"

render() { rsvg-convert -w "$1" -h "$1" "$svg" -o "$2"; }

work="$(mktemp -d "${TMPDIR:-/tmp}/djg-icons.XXXXXX")"
trap 'rm -rf "$work"' EXIT

iconset="$work/icon.iconset"
mkdir "$iconset"
for size in 16 32 128 256 512; do
  render "$size" "$iconset/icon_${size}x${size}.png"
  render "$((size * 2))" "$iconset/icon_${size}x${size}@2x.png"
done
iconutil -c icns "$iconset" -o "$ROOT/assets/icons/icon.icns"
render 256 "$ROOT/assets/icons/icon-256.png"

# Linux 的桌面图标，以及 Windows 的 .ico（里面直接放这几个尺寸的 PNG，Vista 以后都认）
mkdir -p "$ROOT/assets/icons/png"
for size in 16 24 32 48 64 128 256 512; do
  render "$size" "$ROOT/assets/icons/png/icon-${size}.png"
done
python3 - "$ROOT/assets/icons" <<'PY'
import struct, sys
from pathlib import Path

icons = Path(sys.argv[1])
sizes = [16, 24, 32, 48, 64, 128, 256]
images = [(size, (icons / "png" / f"icon-{size}.png").read_bytes()) for size in sizes]
header = struct.pack("<HHH", 0, 1, len(images))
offset = 6 + 16 * len(images)
entries, data = b"", b""
for size, png in images:
    entries += struct.pack("<BBBBHHII", size % 256, size % 256, 0, 0, 1, 32, len(png), offset)
    data += png
    offset += len(png)
(icons / "icon.ico").write_bytes(header + entries + data)
PY

if [ -n "$site_dir" ]; then
  mkdir -p "$site_dir/assets"
  cp "$svg" "$site_dir/assets/icon.svg"
  render 512 "$site_dir/assets/icon-512.png"
  render 32 "$site_dir/assets/favicon-32.png"
  log "图标已更新：assets/icons/ 下的 icon.icns、icon.ico、icon-256.png、png/，以及 ${site_dir}/assets/ 下的网页图标"
else
  log "图标已更新：assets/icons/ 下的 icon.icns、icon.ico、icon-256.png、png/"
fi
