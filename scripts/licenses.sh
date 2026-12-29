#!/usr/bin/env bash
# 生成第三方开源许可清单 target/licenses/licenses.html。
#
# 它会被打进 大结果.app（Contents/Resources/licenses.html，「关于」页的「开源许可」打开的就是它），
# 也会放进 Windows 与 Linux 的安装包，并随官网一起发布到 https://dajieguo.dev/licenses。
# 三个平台共用一份清单（配置里列了所有平台的编译目标）。依赖变了之后，每次发版前都要重新生成。
#
#   scripts/licenses.sh
#
# 需要 cargo-about：cargo install cargo-about --locked。配置在 packaging/licenses/ 下：
# about.toml 里是允许的许可清单，about.hbs 是页面模板。
set -euo pipefail
# shellcheck source=lib/common.sh
source "$(dirname "$0")/lib/common.sh"

need cargo-about "cargo install cargo-about --locked"
need python3

out="$(target_dir)/licenses"
mkdir -p "$out"
cd "$ROOT"

# --workspace：安装包里除了主程序，还有电脑操作的辅助程序（djg-computer-helper），两边的依赖都要列。
cargo about generate \
  --config packaging/licenses/about.toml \
  --workspace \
  --locked \
  --output-file "$out/licenses.html" \
  packaging/licenses/about.hbs

# Sparkle 不是 cargo 依赖，它的许可在发行包的 LICENSE 里：补进页面的占位处。
# Sparkle 只随 macOS 版分发；别的系统上生成的清单（Windows 的 CI）没有它的文件，占位换成一句说明。
if [ "$(uname -s)" = Darwin ]; then
  sparkle="$(bash "$ROOT/scripts/macos/sparkle.sh")"
  python3 - "$out/licenses.html" "$sparkle/LICENSE" << 'PY'
import html
import sys

page, license_file = sys.argv[1:3]
text = open(page, encoding="utf-8").read()
marker = "<!--SPARKLE_LICENSE-->"
if marker not in text:
    sys.exit("模板里没有 Sparkle 的占位符")
with open(license_file, encoding="utf-8") as handle:
    text = text.replace(marker, html.escape(handle.read().strip()))
open(page, "w", encoding="utf-8").write(text)
PY
else
  grep -q '<!--SPARKLE_LICENSE-->' "$out/licenses.html" || die "模板里没有 Sparkle 的占位符"
  sed -i.bak 's|<!--SPARKLE_LICENSE-->|Sparkle 只随 macOS 版分发，它自带的第三方代码的许可见 https://dajieguo.dev/licenses|' "$out/licenses.html"
  rm -f "$out/licenses.html.bak"
fi

log "许可清单：${out}/licenses.html（$(du -h "$out/licenses.html" | cut -f1)）"
