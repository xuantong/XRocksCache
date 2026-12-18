# 构建镜像（国内可通过 --build-arg 指定 1ms 等镜像源及 USE_CN_MIRROR=1 加速 apt 与 crates.io）
ARG RUST_IMAGE=rust:bookworm
ARG RUNTIME_IMAGE=debian:bookworm-slim

FROM ${RUST_IMAGE} AS build
ARG USE_CN_MIRROR=0

RUN if [ "$USE_CN_MIRROR" = "1" ]; then \
      sed -i 's|deb.debian.org|mirrors.aliyun.com|g; s|security.debian.org|mirrors.aliyun.com|g' /etc/apt/sources.list.d/debian.sources 2>/dev/null || \
      sed -i 's|deb.debian.org|mirrors.aliyun.com|g; s|security.debian.org|mirrors.aliyun.com|g' /etc/apt/sources.list 2>/dev/null || true; \
      mkdir -p "${CARGO_HOME:-/usr/local/cargo}"; \
      printf '[source.crates-io]\nreplace-with = "rsproxy-sparse"\n[source.rsproxy-sparse]\nregistry = "sparse+https://rsproxy.cn/index/"\n' > "${CARGO_HOME:-/usr/local/cargo}/config.toml"; \
    fi && \
    apt-get update && \
    apt-get install -y --no-install-recommends clang libclang-dev g++ pkg-config && \
    rm -rf /var/lib/apt/lists/*

WORKDIR /xrockscache
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN --mount=type=cache,id=xrc-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=xrc-cargo-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=xrc-cargo-target,target=/xrockscache/target \
    cargo build --release --bin xrockscache --bin xrcbench && \
    cp /xrockscache/target/release/xrockscache /out_xrockscache && \
    cp /xrockscache/target/release/xrcbench /out_xrcbench

# 运行镜像
FROM ${RUNTIME_IMAGE}
ARG USE_CN_MIRROR=0

RUN if [ "$USE_CN_MIRROR" = "1" ]; then \
      sed -i 's|deb.debian.org|mirrors.aliyun.com|g; s|security.debian.org|mirrors.aliyun.com|g' /etc/apt/sources.list.d/debian.sources 2>/dev/null || \
      sed -i 's|deb.debian.org|mirrors.aliyun.com|g; s|security.debian.org|mirrors.aliyun.com|g' /etc/apt/sources.list 2>/dev/null || true; \
    fi && \
    apt-get update && \
    apt-get install -y --no-install-recommends ca-certificates redis-tools && \
    rm -rf /var/lib/apt/lists/* && \
    groupadd --gid=999 -r xrockscache && \
    useradd --uid=999 -r -g xrockscache xrockscache && \
    mkdir -p /etc/xrockscache /var/lib/xrockscache && \
    chown -R xrockscache:xrockscache /var/lib/xrockscache

LABEL org.opencontainers.image.title="XRocksCache" \
      org.opencontainers.image.description="Ultra-low-cost, high-speed disk-backed Redis-compatible read cache powered by RocksDB" \
      org.opencontainers.image.source="https://github.com/xuantong/XRocksCache" \
      org.opencontainers.image.licenses="Apache-2.0"

COPY --from=build /out_xrockscache /bin/xrockscache
COPY --from=build /out_xrcbench /bin/xrcbench
COPY ./LICENSE ./NOTICE /xrockscache/
COPY ./xrockscache.conf /etc/xrockscache/xrockscache.conf

USER 999
VOLUME /var/lib/xrockscache
EXPOSE 6666 8080

HEALTHCHECK --interval=30s --timeout=3s --start-period=10s --retries=3 \
    CMD redis-cli -h 127.0.0.1 -p 6666 PING | grep -E '(PONG|NOAUTH)' || exit 1

ENTRYPOINT ["xrockscache", "-c", "/etc/xrockscache/xrockscache.conf", "-dir", "/var/lib/xrockscache", "-bind", "0.0.0.0"]
