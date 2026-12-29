#!/usr/bin/env bash
# 下载并校验固定版本的 Sparkle，打印它的目录（里面有 Sparkle.framework 和 bin/ 下的签名工具）。
#
# 更新包的签名私钥在本机钥匙串里，账号名是 APP_ID（com.xwzy.dajieguo），对应的公钥提交在
# packaging/macos/sparkle-public-key.txt。私钥丢了就再也发不出能被老用户接受的更新，务必备份：
#   <sparkle 目录>/bin/generate_keys --account com.xwzy.dajieguo -x <备份文件>   导出私钥（放进密码管理器，别进仓库）
#   <sparkle 目录>/bin/generate_keys --account com.xwzy.dajieguo -f <备份文件>   换一台机器时导入
set -euo pipefail
# shellcheck source=../lib/common.sh
source "$(dirname "$0")/../lib/common.sh"

version=2.9.0
sha256=01e0f0ebf6614061ea816d414de50f937d64ffa6822ad572243031ca3676fe19
cache="$(target_dir)/sparkle"
sparkle="$cache/$version"
if [ ! -x "$sparkle/bin/generate_appcast" ]; then
  mkdir -p "$cache"
  work="$(mktemp -d "$cache/download.XXXXXX")"
  trap 'rm -rf "$work"' EXIT
  archive="$work/Sparkle.tar.xz"
  curl -fsSL --retry 3 --max-time 300 \
    "https://github.com/sparkle-project/Sparkle/releases/download/$version/Sparkle-$version.tar.xz" \
    -o "$archive"
  printf '%s  %s\n' "$sha256" "$archive" | shasum -a 256 -c - >&2
  mkdir "$work/framework"
  tar -xJf "$archive" -C "$work/framework"
  if [ ! -x "$sparkle/bin/generate_appcast" ]; then
    mv "$work/framework" "$sparkle"
  fi
fi
printf '%s\n' "$sparkle"
