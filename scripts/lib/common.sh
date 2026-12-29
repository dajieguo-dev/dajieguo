# shellcheck shell=bash
# shellcheck disable=SC2034 # 这里的常量是给 source 它的脚本用的
# 各脚本共用的常量与函数，用 `source` 引入，不直接执行。
#
# 写法兼容 macOS 自带的 bash 3.2：不用关联数组、mapfile、${var^^}，空数组展开要写成 ${a[@]+"${a[@]}"}。

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"

APP_NAME="大结果"            # 给人看的名字：.app 名、安装包（dmg 卷）名。英文 / 拼音名是 Dajieguo
# 安装包的文件名（也是网址、R2 对象名、Sparkle 更新源里的地址）单独定：保持 ASCII，网址里不用编码。
# 想让下载到的文件也叫「大结果-…」就改这一行，但要先在本机走一遍发布流水线。
PACKAGE_NAME="Dajieguo"
APP_ID="${APP_ID:-com.xwzy.dajieguo}"   # Bundle ID，同时是 Sparkle 签名密钥在钥匙串里的账号名
BIN_NAME="dajieguo"          # 可执行文件名
PACKAGE="djg-app"            # cargo 包名
HOMEPAGE="${HOMEPAGE:-https://dajieguo.dev/}"

# 电脑操作辅助程序：独立的小 App，随包打在 大结果.app/Contents/Helpers 里（运行时由主程序复制到
# ~/Library/Application Support/Dajieguo/ 再启动，见 AGENTS.md 3.1）。系统里的屏幕录制、辅助功能授权
# 按它的 Bundle ID 与签名记账，所以这些名字不能改。
HELPER_APP_NAME="大结果 Computer"
HELPER_ID="${HELPER_ID:-com.xwzy.dajieguo.computer}"
HELPER_BIN_NAME="dajieguo-computer"
HELPER_PACKAGE="djg-computer-helper"

# macOS 最低系统版本：编译时的 deployment target 与 Info.plist 的 LSMinimumSystemVersion 共用这一个值。
MACOS_MIN_VERSION="${MACOS_MIN_VERSION:-11.0}"
# 辅助程序用 ScreenCaptureKit 截屏，要 macOS 13；更老的系统上主程序会提示电脑操作用不了。
HELPER_MIN_VERSION="${HELPER_MIN_VERSION:-13.0}"

log() { printf '\033[1;34m==>\033[0m %s\n' "$*" >&2; }
warn() { printf '\033[1;33mwarning:\033[0m %s\n' "$*" >&2; }
die() {
  printf '\033[1;31merror:\033[0m %s\n' "$*" >&2
  exit 1
}

need() {
  command -v "$1" > /dev/null 2>&1 || die "缺少命令 ${1}${2:+（${2}）}"
}

# 版本号的唯一来源是根 Cargo.toml 的 [workspace.package].version，直接读这个文件。
# 不用 `cargo pkgid`：Cargo.lock 过期时它报的是锁文件里的旧版本，会让安装包悄悄带上错的版本号。
# 锁文件有没有跟上由 `scripts/version.sh check` 和 `cargo build --locked` 负责拦住。
app_version() {
  local version
  version="$(awk '
    /^\[/ { section = $0 }
    section == "[workspace.package]" && /^version[[:space:]]*=/ {
      line = $0
      sub(/^version[[:space:]]*=[[:space:]]*"/, "", line)
      sub(/".*$/, "", line)
      print line
      exit
    }
  ' "$ROOT/Cargo.toml")"
  [ -n "$version" ] || die "根 Cargo.toml 的 [workspace.package] 里没有找到 version"
  printf '%s' "$version"
}

# 去掉预发布 / 构建元数据后缀：1.2.3-rc.1+abc → 1.2.3。macOS 的 Bundle 版本只认纯数字。
version_core() {
  printf '%s' "${1%%[-+]*}"
}

# cargo 的输出目录（尊重 CARGO_TARGET_DIR）。
target_dir() {
  printf '%s' "${CARGO_TARGET_DIR:-$ROOT/target}"
}

# 最终发布文件的输出目录。
dist_dir() {
  printf '%s' "${DIST_DIR:-$ROOT/dist}"
}

# 统一的架构名 → cargo 的 target 目录名。官网按架构分别发布，不做 universal。
macos_triple() {
  case "$1" in
    arm64) printf 'aarch64-apple-darwin' ;;
    x64) printf 'x86_64-apple-darwin' ;;
    *) die "不支持的 macOS 架构：${1}（arm64 | x64）" ;;
  esac
}

# 某个架构编译出来的 macOS 二进制放在哪。
macos_binary() {
  printf '%s/%s/release/%s' "$(target_dir)" "$(macos_triple "$1")" "$BIN_NAME"
}

# 辅助程序的二进制放在哪。
macos_helper_binary() {
  printf '%s/%s/release/%s' "$(target_dir)" "$(macos_triple "$1")" "$HELPER_BIN_NAME"
}

# 安装包的基础文件名（不含扩展名）：Dajieguo-0.1.0-macos-arm64（用 PACKAGE_NAME，不是 .app 的名字）
package_base() {
  printf '%s-%s-macos-%s' "$PACKAGE_NAME" "$1" "$2"
}

# 本机的架构，写成官网用的名字：arm64 | x64。
host_arch() {
  case "$(uname -m)" in
    arm64 | aarch64) printf 'arm64' ;;
    x86_64 | amd64) printf 'x64' ;;
    *) die "不支持的本机架构：$(uname -m)" ;;
  esac
}

# Linux 版：统一的架构名 → Docker 平台与 deb 里用的架构名（编译环境镜像的标签也用它）。
linux_deb_arch() {
  case "$1" in
    arm64) printf 'arm64' ;;
    x64) printf 'amd64' ;;
    *) die "不支持的 Linux 架构：${1}（arm64 | x64）" ;;
  esac
}

# Linux 版编译出来的二进制放在哪个目录（里面是 dajieguo 和 djg）。
linux_bin_dir() {
  printf '%s/linux-%s' "$(target_dir)" "$1"
}

# Linux 安装包的基础文件名（不含扩展名）：Dajieguo-0.10.0-linux-x64
linux_package_base() {
  printf '%s-%s-linux-%s' "$PACKAGE_NAME" "$1" "$2"
}

# Windows 安装包的基础文件名（不含扩展名）：Dajieguo-0.10.0-windows-x64
windows_package_base() {
  printf '%s-%s-windows-%s' "$PACKAGE_NAME" "$1" "$2"
}
