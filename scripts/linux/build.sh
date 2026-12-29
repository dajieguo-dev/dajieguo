#!/usr/bin/env bash
# 编译 Linux 版：在 Docker 里（Ubuntu 22.04，glibc 2.35）编出 dajieguo 和 djg。
#
#   scripts/linux/build.sh [--arch arm64|x64] [--test] [--rebuild-image]
#
# 为什么用 Docker：在比较老的系统上编出来的程序，比它新的发行版都能跑；也不用管本机是 macOS 还是 Linux。
# 本机架构和目标架构不同时，Docker 用模拟运行，会慢不少。
# 产物放在 <target>/linux-<架构>/，接着用 scripts/linux/package.sh 打成 tar.gz 和 deb。
#   --test            先在容器里跑一遍 cargo test --workspace
#   --rebuild-image   重新构建编译环境镜像（改了 scripts/linux/Dockerfile 之后）
# 国内网络下可以用环境变量换镜像：APT_MIRROR=https://mirrors.ustc.edu.cn RUSTUP_MIRROR=https://rsproxy.cn
# CRATES_MIRROR=sparse+https://rsproxy.cn/index/（见 scripts/linux/Dockerfile）。
set -euo pipefail
# shellcheck source=../lib/common.sh
source "$(dirname "$0")/../lib/common.sh"

arch=""
run_tests=0
rebuild_image=0
while [ $# -gt 0 ]; do
  case "$1" in
    --arch)
      arch="${2:-}"
      shift 2
      ;;
    --test)
      run_tests=1
      shift
      ;;
    --rebuild-image)
      rebuild_image=1
      shift
      ;;
    -h | --help)
      sed -n '2,15p' "$0"
      exit 0
      ;;
    *) die "用法：scripts/linux/build.sh [--arch arm64|x64] [--test] [--rebuild-image]" ;;
  esac
done
[ -n "$arch" ] || arch="$(host_arch)"
docker_arch="$(linux_deb_arch "$arch")"
need docker "安装 Docker Desktop 或 OrbStack"
bash "$ROOT/scripts/version.sh" check

image="djg-linux-builder:${docker_arch}"
if [ "$rebuild_image" = 1 ] || ! docker image inspect "$image" > /dev/null 2>&1; then
  build_args=()
  for name in APT_MIRROR RUSTUP_MIRROR CRATES_MIRROR RUST_VERSION; do
    [ -z "${!name:-}" ] || build_args+=(--build-arg "${name}=${!name}")
  done
  log "构建编译环境镜像 ${image}"
  docker build --platform "linux/${docker_arch}" -t "$image" \
    ${build_args[@]+"${build_args[@]}"} "$ROOT/scripts/linux"
fi

out="$(linux_bin_dir "$arch")"
mkdir -p "$out"
log "编译 Linux ${arch}（版本 $(app_version)）"
# 源码只读挂进去；编译结果和下载的依赖放在命名卷里，下次增量编译
docker run --rm --platform "linux/${docker_arch}" \
  -v "$ROOT":/src:ro \
  -v "djg-cargo-${docker_arch}":/opt/cargo/registry \
  -v "djg-target-${docker_arch}":/target \
  -v "$out":/out \
  -e CARGO_TARGET_DIR=/target \
  -e RUN_TESTS="$run_tests" \
  -e HOST_UID="$(id -u)" -e HOST_GID="$(id -g)" \
  "$image" bash -c '
    set -euo pipefail
    if [ "$RUN_TESTS" = 1 ]; then
      DAJIEGUO_HOME="$(mktemp -d)" cargo test --workspace --locked --no-fail-fast
    fi
    cargo build --release --locked -p djg-app -p djg-cli
    install -m 755 /target/release/dajieguo /target/release/djg /out/
    chown "$HOST_UID:$HOST_GID" /out/dajieguo /out/djg
    glibc="$(objdump -T /out/dajieguo | grep -o "GLIBC_[0-9.]*" | sort -V | uniq | tail -1)"
    echo "需要的 glibc 符号版本最高到 ${glibc}"
    [ "$(printf "%s\n" "${glibc#GLIBC_}" 2.35 | sort -V | tail -1)" = 2.35 ] \
      || { echo "error: 依赖了比 2.35 更新的 glibc，老一点的发行版跑不起来" >&2; exit 1; }
  '

log "Linux ${arch} 编译完成：${out}（dajieguo $(du -h "$out/dajieguo" | cut -f1 | tr -d ' ')，djg $(du -h "$out/djg" | cut -f1 | tr -d ' ')）"
