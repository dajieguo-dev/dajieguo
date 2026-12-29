#!/bin/sh
# 大结果 · Dajieguo 的 Linux 安装脚本（tar.gz 里自带；装好后卸载用 share/dajieguo/uninstall.sh）。
#
#   ./install.sh                          装给当前用户（~/.local，不需要 root）
#   sudo ./install.sh --prefix /usr/local 装给所有用户
#   ./install.sh --uninstall [--prefix …] 卸载
#
# 做的事：把 dajieguo 和 djg 放进 <前缀>/bin，把菜单项、图标、许可清单放进 <前缀>/share。不改别的任何地方。
set -eu

prefix="${HOME:-}/.local"
prefix_given=0
action=install
case "$(basename "$0")" in uninstall.sh) action=uninstall ;; esac

say() {
  case "${LC_ALL:-${LC_MESSAGES:-${LANG:-}}}" in
    zh*) printf '%s\n' "$1" ;;
    *) printf '%s\n' "$2" ;;
  esac
}

usage() {
  say "用法：install.sh [--prefix <目录>] [--uninstall]（默认装到 ~/.local）" \
    "Usage: install.sh [--prefix <dir>] [--uninstall]  (installs to ~/.local by default)"
}

while [ $# -gt 0 ]; do
  case "$1" in
    --prefix)
      [ $# -ge 2 ] || { usage >&2; exit 1; }
      prefix="$2"
      prefix_given=1
      shift 2
      ;;
    --prefix=*)
      prefix="${1#--prefix=}"
      prefix_given=1
      shift
      ;;
    --uninstall)
      action=uninstall
      shift
      ;;
    -h | --help)
      usage
      exit 0
      ;;
    *)
      usage >&2
      exit 1
      ;;
  esac
done

# 从装好之后的 uninstall.sh 运行时，前缀就是它自己所在位置往上三层（<前缀>/share/dajieguo/uninstall.sh）
if [ "$action" = uninstall ] && [ "$(basename "$0")" = uninstall.sh ] && [ "$prefix_given" = 0 ]; then
  here_dir="$(cd "$(dirname "$0")" && pwd)"
  case "$here_dir" in
    */share/dajieguo) prefix="${here_dir%/share/dajieguo}" ;;
  esac
fi

case "$prefix" in
  /*) ;;
  *)
    say "--prefix 要写绝对路径：$prefix" "--prefix must be an absolute path: $prefix" >&2
    exit 1
    ;;
esac
case "$prefix" in
  *'|'* | *'&'* | *[\\]* | *'"'*)
    say "安装目录里不能有 | & \\ \" 这些字符：$prefix" "The install path must not contain | & \\ or \": $prefix" >&2
    exit 1
    ;;
esac

refresh_caches() {
  if command -v gtk-update-icon-cache > /dev/null 2>&1 && [ -f "$prefix/share/icons/hicolor/index.theme" ]; then
    gtk-update-icon-cache -q -t -f "$prefix/share/icons/hicolor" 2> /dev/null || true
  fi
  if command -v update-desktop-database > /dev/null 2>&1; then
    update-desktop-database -q "$prefix/share/applications" 2> /dev/null || true
  fi
}

if [ "$action" = uninstall ]; then
  rm -f "$prefix/bin/dajieguo" "$prefix/bin/djg" \
    "$prefix/share/applications/dajieguo.desktop" \
    "$prefix/share/dajieguo/licenses.html" "$prefix/share/dajieguo/uninstall.sh"
  rmdir "$prefix/share/dajieguo" 2> /dev/null || true
  for icon in "$prefix"/share/icons/hicolor/*/apps/dajieguo.png; do
    if [ -e "$icon" ]; then rm -f "$icon"; fi
  done
  refresh_caches
  say "已卸载。你的会话和设置还在 ~/.dajieguo，不需要的话可以自己删掉。" \
    "Uninstalled. Your sessions and settings are still in ~/.dajieguo; delete it yourself if you don't need it."
  exit 0
fi

here="$(cd "$(dirname "$0")" && pwd)"
if [ ! -x "$here/bin/dajieguo" ]; then
  say "找不到 $here/bin/dajieguo：请在解压出来的目录里运行这个脚本。" \
    "Cannot find $here/bin/dajieguo: run this script from the extracted folder." >&2
  exit 1
fi
if [ -z "${HOME:-}" ] && [ "$prefix" = "/.local" ]; then
  say "没有 HOME 环境变量，请用 --prefix 指定安装目录。" "HOME is not set; pass --prefix." >&2
  exit 1
fi

install -d "$prefix/bin" "$prefix/share/applications" "$prefix/share/dajieguo"
install -m 755 "$here/bin/dajieguo" "$prefix/bin/dajieguo"
install -m 755 "$here/bin/djg" "$prefix/bin/djg"
for icon in "$here"/share/icons/hicolor/*/apps/dajieguo.png; do
  size="$(basename "$(dirname "$(dirname "$icon")")")"
  install -d "$prefix/share/icons/hicolor/$size/apps"
  install -m 644 "$icon" "$prefix/share/icons/hicolor/$size/apps/dajieguo.png"
done
install -m 644 "$here/share/dajieguo/licenses.html" "$prefix/share/dajieguo/licenses.html"
install -m 755 "$here/install.sh" "$prefix/share/dajieguo/uninstall.sh"
# 菜单项里的 Exec 写成绝对路径：~/.local/bin 不一定在桌面环境的 PATH 里
sed "s|^Exec=.*|Exec=\"$prefix/bin/dajieguo\"|" "$here/share/applications/dajieguo.desktop" \
  > "$prefix/share/applications/dajieguo.desktop"
chmod 644 "$prefix/share/applications/dajieguo.desktop"
refresh_caches

say "已安装到 $prefix。在应用菜单里找「大结果」，或运行 $prefix/bin/dajieguo。" \
  "Installed to $prefix. Find \"Dajieguo\" in your application menu, or run $prefix/bin/dajieguo."
case ":${PATH:-}:" in
  *":$prefix/bin:"*) ;;
  *)
    say "提示：$prefix/bin 不在 PATH 里；想在终端里直接用 djg 命令，请把它加进 PATH。" \
      "Note: $prefix/bin is not in your PATH; add it to use the djg command from a terminal."
    ;;
esac
say "卸载：$prefix/share/dajieguo/uninstall.sh" "To uninstall: $prefix/share/dajieguo/uninstall.sh"
