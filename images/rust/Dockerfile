# Rust CI image: the runner image plus a pinned Rust toolchain, C/C++ compilers,
# Linux FUSE (libfuse 2 and 3, headers and tools), and slicecache (compile cache).
# Projects that mount FUSE in their tests can do so here. Label: rust-ci.
FROM ghcr.io/actions/actions-runner:latest
ARG RUST_VERSION=1.100.0
USER root
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      build-essential clang lld pkg-config python3 git curl ca-certificates \
      libfuse3-dev fuse3 libfuse-dev attr jq libssl-dev cmake ninja-build \
    && rm -rf /var/lib/apt/lists/*
USER runner
ENV PATH=/home/runner/.cargo/bin:$PATH
RUN curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain ${RUST_VERSION} \
      --component clippy --component rustfmt --component llvm-tools-preview \
    && rustc --version && cargo --version
# Extra pinned toolchains (change them to what your projects pin).
RUN rustup toolchain install 1.100.1 --profile minimal --component clippy --component rustfmt \
    && rustup toolchain install 1.85 --profile minimal
# slicecache is pinned; change SLICECACHE_VERSION to update it.
ARG SLICECACHE_VERSION=0.5.1
RUN base=https://github.com/o2alexanderfedin/slicecache/releases/download/v${SLICECACHE_VERSION} \
    && curl -fsSL "$base/install.sh" | SLICECACHE_DOWNLOAD="$base" sh \
    && (ls ~/.local/bin ~/.cargo/config.toml 2>/dev/null; true)
# Cache folders exist and belong to runner, so a new cache volume on them is writable.
RUN mkdir -p /home/runner/.cargo/registry /home/runner/.cargo/git /home/runner/.cache
# CMake builds (also the cmake of -sys crates) go through slicecache.
ENV CMAKE_C_COMPILER_LAUNCHER=/home/runner/.local/share/slicecache/bin/sccache \
    CMAKE_CXX_COMPILER_LAUNCHER=/home/runner/.local/share/slicecache/bin/sccache
# Nested Docker (Docker-in-Docker). The runner image already has dockerd,
# containerd and runc; this adds iptables and the official dind cgroup script
# (from docker:dind, pinned by digest). The dispatcher runs this image
# --privileged with DISPATCHER_DIND=1 and one /var/lib/docker volume per slot.
USER root
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends iptables \
    && rm -rf /var/lib/apt/lists/*
COPY --from=docker:dind@sha256:2e5afaf0dca61bfd7da2939d4d446772b9fdcd2f9da0d18a4613d4a454dfb30c /usr/local/bin/dind /usr/local/bin/dind
COPY dind-entry.sh /usr/local/bin/dind-entry
VOLUME /var/lib/docker
USER runner
ENTRYPOINT ["/usr/local/bin/dind-entry"]
CMD ["/bin/bash"]
