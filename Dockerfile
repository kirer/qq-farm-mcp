# QQ 农场常驻服务
#
# 多阶段构建：先在 Rust 镜像里编译，再把二进制拷进精简运行镜像。
# 默认参数适配国内镜像源；海外构建可通过 --build-arg 覆盖为官方源，例如：
#   docker build --build-arg RUST_IMAGE=rust:1-slim --build-arg DEBIAN_IMAGE=debian:bookworm-slim \
#                --build-arg APT_MIRROR="" --build-arg CARGO_MIRROR="" -t qqfarm-daemon .

ARG RUST_IMAGE=docker.m.daocloud.io/library/rust:1-slim
ARG DEBIAN_IMAGE=docker.m.daocloud.io/library/debian:bookworm-slim

FROM ${RUST_IMAGE} AS builder

ARG APT_MIRROR=mirrors.aliyun.com
ARG CARGO_MIRROR=sparse+https://rsproxy.cn/index/
ARG CARGO_PROFILE=deploy

WORKDIR /build

# protoc 用于编译 .proto
RUN if [ -n "${APT_MIRROR}" ]; then \
        sed -i "s|deb.debian.org|${APT_MIRROR}|g" /etc/apt/sources.list.d/debian.sources 2>/dev/null || \
        sed -i "s|deb.debian.org|${APT_MIRROR}|g" /etc/apt/sources.list 2>/dev/null || true; \
    fi && \
    apt-get update && apt-get install -y --no-install-recommends \
        protobuf-compiler \
        pkg-config \
        libssl-dev \
    && rm -rf /var/lib/apt/lists/*

RUN if [ -n "${CARGO_MIRROR}" ]; then \
        mkdir -p /usr/local/cargo && \
        printf '[source.crates-io]\nreplace-with = "mirror"\n[source.mirror]\nregistry = "%s"\n' "${CARGO_MIRROR}" > /usr/local/cargo/config.toml; \
    fi

COPY Cargo.toml Cargo.lock ./
COPY crates ./crates

RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/build/target \
    cargo build --profile "${CARGO_PROFILE}" --bin qqfarm-daemon && \
    cp "/build/target/${CARGO_PROFILE}/qqfarm-daemon" /usr/local/bin/qqfarm-daemon

# ---- 运行镜像 ----
FROM ${DEBIAN_IMAGE}

ARG APT_MIRROR=mirrors.aliyun.com

RUN if [ -n "${APT_MIRROR}" ]; then \
        sed -i "s|deb.debian.org|${APT_MIRROR}|g" /etc/apt/sources.list.d/debian.sources 2>/dev/null || \
        sed -i "s|deb.debian.org|${APT_MIRROR}|g" /etc/apt/sources.list 2>/dev/null || true; \
    fi && \
    apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app

COPY --from=builder /usr/local/bin/qqfarm-daemon /usr/local/bin/qqfarm-daemon
COPY --from=builder /build/crates/tsdk/assets/tsdk.wasm /app/tsdk.wasm
COPY --from=builder /build/crates/tsdk/assets/tsdk-wx.wasm /app/tsdk-wx.wasm

ENV QQFARM_TSDK_WASM=/app/tsdk.wasm
ENV QQFARM_TSDK_WX_WASM=/app/tsdk-wx.wasm
ENV QQFARM_DATA_DIR=/data
ENV QQFARM_LISTEN=0.0.0.0:9527

VOLUME ["/data"]
EXPOSE 9527

# 数据目录必须持久化，否则重启要重新扫码。
# Debian dash 不支持 /dev/tcp，使用 Bash 实现健康检查。
HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
    CMD ["/bin/bash", "-c", "exec 3<>/dev/tcp/127.0.0.1/9527 && printf 'GET /health HTTP/1.0\r\n\r\n' >&3 && IFS= read -r status <&3 && [[ \"$status\" == *' 200 '* ]] "]

CMD ["/usr/local/bin/qqfarm-daemon"]
