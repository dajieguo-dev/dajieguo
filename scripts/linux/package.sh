#!/usr/bin/env bash
# 把 scripts/linux/build.sh 编出来的程序打成 Linux 安装包：
#
#   scripts/linux/package.sh [--arch arm64|x64] [--out <目录>] [--native] [--bin-dir <目录>] [--licenses <文件>]
#
#   dist/Dajieguo-<版本>-linux-<架构>.tar.gz   通用：解压后运行 install.sh（装到 ~/.local，或 --prefix 指定）
#   dist/Dajieguo-<版本>-linux-<架构>.deb      Debian、Ubuntu 及其衍生版：sudo apt install ./文件.deb
#
# 需要先运行 scripts/licenses.sh（许可清单会放进包里）和 scripts/linux/build.sh。
# 打包要用 dpkg-deb，macOS 上没有，所以默认会在编译环境的 Docker 镜像里重新运行自己；
# 在 Ubuntu 22.04 容器 / CI 环境下可加 --native 直接在当前环境打包。
set -euo pipefail
# shellcheck source=../lib/common.sh
source "$(dirname "$0")/../lib/common.sh"

arch=""
out="$(dist_dir)"
native=0
bin_dir_arg=""
licenses_arg=""
while [ $# -gt 0 ]; do
  case "$1" in
    --arch)
      arch="${2:-}"
      shift 2
      ;;
    --out)
      out="${2:-}"
      shift 2
      ;;
    --native)
      native=1
      shift
      ;;
    --bin-dir)
      bin_dir_arg="${2:-}"
      shift 2
      ;;
    --licenses)
      licenses_arg="${2:-}"
      shift 2
      ;;
    -h | --help)
      sed -n '2,/^set -/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *) die "用法：scripts/linux/package.sh [--arch arm64|x64] [--out <目录>] [--native] [--bin-dir <目录>] [--licenses <文件>]" ;;
  esac
done
[ -n "$arch" ] || arch="$(host_arch)"
deb_arch="$(linux_deb_arch "$arch")"

# ---- 在 Docker 里重新运行自己 ---------------------------------------------------------------------
if [ "$native" = 0 ] && [ "${DJG_PACKAGE_IN_DOCKER:-}" != 1 ]; then
  need docker "安装 Docker Desktop 或 OrbStack"
  bin_dir="${bin_dir_arg:-$(linux_bin_dir "$arch")}"
  licenses="${licenses_arg:-$(target_dir)/licenses/licenses.html}"
  [ -x "$bin_dir/dajieguo" ] && [ -x "$bin_dir/djg" ] || die "没有找到编译好的程序：先运行 scripts/linux/build.sh --arch ${arch}"
  [ -f "$licenses" ] || die "没有找到许可清单：先运行 scripts/licenses.sh"
  mkdir -p "$out"
  # 包里所有文件的修改时间统一成最后一次提交的时间，同样的内容打出来的包才一样
  epoch="$(git -C "$ROOT" log -1 --format=%ct 2> /dev/null || date +%s)"
  docker run --rm --platform "linux/${deb_arch}" \
    -v "$ROOT":/src:ro \
    -v "$bin_dir":/bin-in:ro \
    -v "$licenses":/licenses.html:ro \
    -v "$out":/out \
    -e DJG_PACKAGE_IN_DOCKER=1 -e SOURCE_DATE_EPOCH="$epoch" \
    -e HOST_UID="$(id -u)" -e HOST_GID="$(id -g)" \
    "djg-linux-builder:${deb_arch}" bash /src/scripts/linux/package.sh --arch "$arch" --out /out
  base="$(linux_package_base "$(app_version)" "$arch")"
  log "已生成 ${out}/${base}.tar.gz（$(du -h "$out/$base.tar.gz" | cut -f1 | tr -d ' ')）和 ${base}.deb（$(du -h "$out/$base.deb" | cut -f1 | tr -d ' ')）"
  exit 0
fi

# ---- 下面在容器内或 --native 模式下运行 -----------------------------------------------------------
need dpkg-deb
if [ -n "$bin_dir_arg" ]; then
  bin_dir="$bin_dir_arg"
elif [ "${DJG_PACKAGE_IN_DOCKER:-}" = 1 ]; then
  bin_dir="/bin-in"
else
  bin_dir="$(linux_bin_dir "$arch")"
fi
if [ -n "$licenses_arg" ]; then
  licenses="$licenses_arg"
elif [ "${DJG_PACKAGE_IN_DOCKER:-}" = 1 ]; then
  licenses="/licenses.html"
else
  licenses="$(target_dir)/licenses/licenses.html"
fi
if [ "${DJG_PACKAGE_IN_DOCKER:-}" = 1 ]; then
  out="/out"
fi
[ -x "$bin_dir/dajieguo" ] && [ -x "$bin_dir/djg" ] \
  || die "没有找到编译好的程序：${bin_dir}（先运行 scripts/linux/build.sh --arch ${arch} 或指定 --bin-dir）"
[ -f "$licenses" ] \
  || die "没有找到许可清单：${licenses}（先运行 scripts/licenses.sh 或指定 --licenses）"
mkdir -p "$out"
out="$(cd "$out" && pwd)"

version="$(app_version)"
base="$(linux_package_base "$version" "$arch")"
stage="$(mktemp -d)"
trap 'rm -rf -- "$stage"' EXIT
root="$stage/$base"

# 目录布局和装到 /usr 之后一样：bin、share/applications、share/icons、share/dajieguo
install -d "$root/bin" "$root/share/applications" "$root/share/dajieguo"
install -m 755 "$bin_dir/dajieguo" "$bin_dir/djg" "$root/bin/"
install -m 644 "$ROOT/packaging/linux/dajieguo.desktop" "$root/share/applications/dajieguo.desktop"
for size in 16 24 32 48 64 128 256 512; do
  install -D -m 644 "$ROOT/assets/icons/png/icon-${size}.png" "$root/share/icons/hicolor/${size}x${size}/apps/dajieguo.png"
done
install -m 644 "$licenses" "$root/share/dajieguo/licenses.html"
install -m 755 "$ROOT/packaging/linux/install.sh" "$root/install.sh"

epoch="${SOURCE_DATE_EPOCH:-$(git -C "$ROOT" log -1 --format=%ct 2> /dev/null || date +%s)}"
find "$stage" -exec touch -h -d "@${epoch}" {} +

# ---- tar.gz ------------------------------------------------------------------------------------
tarball="$base.tar.gz"
(cd "$stage" && tar --sort=name --owner=0 --group=0 --numeric-owner -cf - "$base" | gzip -9n > "$stage/$tarball")
install -m 644 "$stage/$tarball" "$out/$tarball"

# ---- deb ---------------------------------------------------------------------------------------
deb_root="$stage/deb"
install -d "$deb_root/DEBIAN" "$deb_root/usr"
cp -a "$root/bin" "$deb_root/usr/bin"
cp -a "$root/share" "$deb_root/usr/share"
size_kb="$(du -sk "$deb_root/usr" | cut -f1)"
# Debian/dpkg 版本规则里 0.24.0-rc.1 大于 0.24.0，将第一个 '-' 转为 '~' 以确保预发布版能平滑升级到正式版
deb_version="${version/-/\~}"
cat > "$deb_root/DEBIAN/control" << EOF
Package: dajieguo
Version: ${deb_version}
Architecture: ${deb_arch}
Maintainer: Dajieguo <feedback@dajieguo.dev>
Installed-Size: ${size_kb}
Depends: libc6 (>= 2.35), libgcc-s1, libxcb1, libxkbcommon0, libxkbcommon-x11-0
Recommends: libvulkan1, mesa-vulkan-drivers, libwayland-client0, libfontconfig1, libfreetype6, xdg-utils, git
Suggests: fonts-noto-cjk
Section: devel
Priority: optional
Homepage: ${HOMEPAGE}
Description: Dajieguo (大结果), a local AI coding agent
 Reads your code, edits files and runs commands in your own project folders,
 with permission modes that keep every step under your control. Works with
 many model providers and keeps your sessions and API keys on your machine.
EOF
find "$deb_root" -exec touch -h -d "@${epoch}" {} +
dpkg-deb --root-owner-group -Zxz --build "$deb_root" "$stage/$base.deb" > /dev/null
install -m 644 "$stage/$base.deb" "$out/$base.deb"

if [ -n "${HOST_UID:-}" ] && [ -n "${HOST_GID:-}" ]; then
  chown "$HOST_UID:$HOST_GID" "$out/$tarball" "$out/$base.deb" 2> /dev/null || true
fi
if [ "${DJG_PACKAGE_IN_DOCKER:-}" != 1 ]; then
  log "已生成 ${out}/${tarball}（$(du -h "$out/$tarball" | cut -f1 | tr -d ' ')）和 ${base}.deb（$(du -h "$out/$base.deb" | cut -f1 | tr -d ' ')）"
fi
