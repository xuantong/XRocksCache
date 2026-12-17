# 构建镜像
FROM rust:bookworm AS build

RUN apt-get update && \
    apt-get install -y --no-install-recommends clang libclang-dev g++ pkg-config && \
    rm -rf /var/lib/apt/lists/*

WORKDIR /xrockscache
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --bin xrockscache && \
    cp /xrockscache/target/release/xrockscache /out_xrockscache

# 运行镜像
FROM debian:bookworm-slim

RUN apt-get update && \
    apt-get install -y --no-install-recommends ca-certificates redis-tools && \
    rm -rf /var/lib/apt/lists/* && \
    groupadd --gid=999 -r xrockscache && \
    useradd --uid=999 -r -g xrockscache xrockscache && \
    mkdir -p /etc/xrockscache /var/lib/xrockscache && \
    chown -R xrockscache:xrockscache /var/lib/xrockscache

COPY --from=build /out_xrockscache /bin/xrockscache
COPY ./LICENSE ./NOTICE /xrockscache/
COPY ./xrockscache.conf /etc/xrockscache/xrockscache.conf

USER 999
VOLUME /var/lib/xrockscache
EXPOSE 6666 8080

HEALTHCHECK --interval=30s --timeout=3s --start-period=10s --retries=3 \
    CMD redis-cli -h 127.0.0.1 -p 6666 PING | grep -E '(PONG|NOAUTH)' || exit 1

ENTRYPOINT ["xrockscache", "-c", "/etc/xrockscache/xrockscache.conf", "-dir", "/var/lib/xrockscache", "-bind", "0.0.0.0"]
