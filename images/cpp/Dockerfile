# C/C++ CI image: the runner image plus GCC, Clang, CMake, Ninja, ccache and
# slicecache (compile cache). Label: cpp-ci.
FROM ghcr.io/actions/actions-runner:latest
USER root
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      build-essential gcc g++ clang clang-tools lld cmake ninja-build ccache pkg-config \
      python3 git curl ca-certificates \
    && rm -rf /var/lib/apt/lists/*
USER runner
# slicecache is pinned; change SLICECACHE_VERSION to update it.
ARG SLICECACHE_VERSION=0.5.1
RUN base=https://github.com/o2alexanderfedin/slicecache/releases/download/v${SLICECACHE_VERSION} \
    && curl -fsSL "$base/install.sh" | SLICECACHE_DOWNLOAD="$base" sh
# Cache folders exist and belong to runner, so a new cache volume on them is writable.
RUN mkdir -p /home/runner/.cache
# CMake builds go through slicecache.
ENV CMAKE_C_COMPILER_LAUNCHER=/home/runner/.local/share/slicecache/bin/sccache \
    CMAKE_CXX_COMPILER_LAUNCHER=/home/runner/.local/share/slicecache/bin/sccache
