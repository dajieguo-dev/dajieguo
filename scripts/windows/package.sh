#!/usr/bin/env bash
# 把编好的 Windows 程序打成安装包：
#
#   scripts/windows/package.sh --bin-dir <放着 dajieguo.exe 和 djg.exe 的目录> [--out <目录>]
#
#   dist/Dajieguo-<版本>-windows-x64-setup.exe   安装程序（NSIS，装给当前用户，不需要管理员权限）
#   dist/Dajieguo-<版本>-windows-x64.zip         免安装版：解压就能用
#
# 程序要在 Windows 上编译（GPUI 的着色器要用 Windows SDK 里的 fxc.exe），所以这个脚本由 GitHub Actions
# 的 Windows 工作流（.github/workflows/windows.yml）在 Git Bash 里运行；装了 makensis 的 Mac 上也能跑（拿别处编好的 exe 打包）。
# 需要先运行 scripts/licenses.sh（许可清单会放进包里）。
set -euo pipefail
# shellcheck source=../lib/common.sh
source "$(dirname "$0")/../lib/common.sh"

bin_dir=""
out="$(dist_dir)"
while [ $# -gt 0 ]; do
  case "$1" in
    --bin-dir)
      bin_dir="${2:-}"
      shift 2
      ;;
    --out)
      out="${2:-}"
      shift 2
      ;;
    -h | --help)
      sed -n '2,13p' "$0"
      exit 0
      ;;
    *) die "用法：scripts/windows/package.sh --bin-dir <目录> [--out <目录>]" ;;
  esac
done
[ -f "$bin_dir/dajieguo.exe" ] && [ -f "$bin_dir/djg.exe" ] || die "${bin_dir:-（没有给 --bin-dir）} 里没有 dajieguo.exe 和 djg.exe"
licenses="$(target_dir)/licenses/licenses.html"
[ -f "$licenses" ] || die "没有找到许可清单：先运行 scripts/licenses.sh"
need makensis "Windows：choco install nsis；macOS：brew install makensis"

version="$(app_version)"
version_core="$(version_core "$version")"
base="$(windows_package_base "$version" x64)"
mkdir -p "$out"
out="$(cd "$out" && pwd)"
stage="$(mktemp -d)"
trap 'rm -rf -- "$stage"' EXIT

# 传给 Windows 程序（makensis）的路径要换成 Windows 的写法；在 Mac 上原样就行
winpath() {
  if command -v cygpath > /dev/null 2>&1; then cygpath -w "$1"; else printf '%s' "$1"; fi
}

# ---- 安装程序 ------------------------------------------------------------------------------------
payload="$stage/payload"
mkdir -p "$payload"
cp "$bin_dir/dajieguo.exe" "$bin_dir/djg.exe" "$payload/"
cp "$licenses" "$payload/licenses.html"
setup="$base-setup.exe"
makensis -V2 -INPUTCHARSET UTF8 \
  -DVERSION="$version" \
  -DVERSION_CORE="$version_core" \
  -DSOURCE="$(winpath "$payload")" \
  -DOUTFILE="$(winpath "$out/$setup")" \
  -DICON="$(winpath "$ROOT/assets/icons/icon.ico")" \
  "$(winpath "$ROOT/packaging/windows/installer.nsi")"

# ---- 免安装的 zip --------------------------------------------------------------------------------
mkdir -p "$stage/zip/$base"
cp "$payload"/* "$stage/zip/$base/"
rm -f "$out/$base.zip"
if command -v 7z > /dev/null 2>&1; then
  (cd "$stage/zip" && 7z a -tzip -mx=9 "$(winpath "$out/$base.zip")" "$base" > /dev/null)
elif command -v zip > /dev/null 2>&1; then
  (cd "$stage/zip" && zip -q -r -9 "$out/$base.zip" "$base")
else
  die "缺少 7z 或 zip，没法打 zip"
fi

log "已生成 ${out}/${setup}（$(du -h "$out/$setup" | cut -f1 | tr -d ' ')）和 ${base}.zip（$(du -h "$out/$base.zip" | cut -f1 | tr -d ' ')）"
