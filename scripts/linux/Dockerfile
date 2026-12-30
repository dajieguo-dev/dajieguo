# Linux 版的编译环境（scripts/linux/build.sh 用）。
#
# 基础镜像用 Ubuntu 22.04（glibc 2.35）：在老系统上编出来的程序，比它新的发行版都能跑。
# 在国内网络下可以用构建参数换镜像，比如：
#   APT_MIRROR=https://mirrors.ustc.edu.cn  RUSTUP_MIRROR=https://rsproxy.cn  CRATES_MIRROR=sparse+https://rsproxy.cn/index/
FROM ubuntu:22.04

ARG APT_MIRROR=
ARG RUSTUP_MIRROR=
ARG CRATES_MIRROR=
ARG RUST_VERSION=1.101.0

ENV DEBIAN_FRONTEND=noninteractive
RUN if [ -n "$APT_MIRROR" ]; then \
      sed -i "s|http://archive.ubuntu.com/ubuntu|$APT_MIRROR/ubuntu|g; s|http://ports.ubuntu.com/ubuntu-ports|$APT_MIRROR/ubuntu-ports|g" /etc/apt/sources.list; \
    fi \
 && apt-get update \
 && apt-get install -y --no-install-recommends \
      build-essential pkg-config curl ca-certificates git cmake python3 file \
      libxkbcommon-dev libxkbcommon-x11-dev libxcb1-dev libxcb-xkb-dev libx11-xcb-dev libx11-dev \
      libwayland-dev libfontconfig1-dev libfreetype6-dev libvulkan-dev libssl-dev \
      libgtk-3-dev libwebkit2gtk-4.1-dev libsoup-3.0-dev \
 && rm -rf /var/lib/apt/lists/*

ENV RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo PATH=/opt/cargo/bin:$PATH
RUN if [ -n "$RUSTUP_MIRROR" ]; then export RUSTUP_DIST_SERVER="$RUSTUP_MIRROR" RUSTUP_UPDATE_ROOT="$RUSTUP_MIRROR/rustup"; fi \
 && curl -sSf "${RUSTUP_MIRROR:-https://sh.rustup.rs}$([ -n "$RUSTUP_MIRROR" ] && echo /rustup-init.sh)" | sh -s -- -y --profile minimal --default-toolchain "$RUST_VERSION" \
 && if [ -n "$CRATES_MIRROR" ]; then \
      printf '[source.crates-io]\nreplace-with = "mirror"\n[source.mirror]\nregistry = "%s"\n' "$CRATES_MIRROR" > /opt/cargo/config.toml; \
    fi

WORKDIR /src
