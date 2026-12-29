#!/usr/bin/env bash
# 编译 macOS 发布版二进制（只能在 macOS 上运行：GPUI 要用 Xcode 命令行工具里的 Metal 编译器）。
#
#   scripts/macos/build.sh [--arch arm64|x64]    默认本机的架构
#
# 产物（主程序的可执行文件名不变，打包后是 大结果.app；加上电脑操作的辅助程序 dajieguo-computer）：
#   arm64   target/aarch64-apple-darwin/release/dajieguo
#   x64     target/x86_64-apple-darwin/release/dajieguo
# Apple 芯片的 Mac 可以直接交叉编译 x64，不需要 Intel 机器。
#
# 之后用 scripts/macos/package.sh 打 .app / .dmg。
set -euo pipefail
# shellcheck source=../lib/common.sh
source "$(dirname "$0")/../lib/common.sh"

case "$(uname -m)" in
  arm64) arch="arm64" ;;
  *) arch="x64" ;;
esac
while [ $# -gt 0 ]; do
  case "$1" in
    --arch)
      arch="${2:?--arch 需要参数：arm64 | x64}"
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

[ "$(uname -s)" = "Darwin" ] || die "编译 macOS 版需要 macOS 和 Xcode 工具链"
need cargo "https://rustup.rs"
need xcrun "xcode-select --install"
triple="$(macos_triple "$arch")" # 校验 --arch

# 不设的话，C / Objective-C 代码会按当前 SDK 的版本编译，产物在旧系统上起不来。
export MACOSX_DEPLOYMENT_TARGET="$MACOS_MIN_VERSION"

if command -v rustup > /dev/null 2>&1; then
  rustup target add "$triple" > /dev/null
fi
log "cargo build --release --target ${triple}（最低 macOS ${MACOS_MIN_VERSION}）"
(cd "$ROOT" && cargo build --release --locked -p "$PACKAGE" --target "$triple")

# 电脑操作辅助程序：用 ScreenCaptureKit，最低 macOS 13
log "cargo build --release --target ${triple} -p ${HELPER_PACKAGE}（最低 macOS ${HELPER_MIN_VERSION}）"
(cd "$ROOT" && MACOSX_DEPLOYMENT_TARGET="$HELPER_MIN_VERSION" cargo build --release --locked -p "$HELPER_PACKAGE" --target "$triple")

result="$(macos_binary "$arch")"
helper="$(macos_helper_binary "$arch")"
log "完成：${result}、${helper}"
lipo -info "$result" >&2
lipo -info "$helper" >&2
