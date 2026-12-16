FROM rust:1.96-alpine AS builder
WORKDIR /build
RUN apk add --no-cache musl-dev
COPY clips/Cargo.toml clips/Cargo.lock ./
COPY clips/src ./src
ARG TARGETARCH
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,id=clips-${TARGETARCH},target=/build/target \
    cargo build --release --locked && cp target/release/relisten-clips /relisten-clips

# Pinned: 1.31.9 fixes the HTTP/2 RCEs CVE-2026-123633 and CVE-2026-123007
FROM nginx:1.31.9-alpine

# Pick up Alpine security fixes the upstream nginx image hasn't been rebuilt with yet
RUN apk upgrade --no-cache && apk add --no-cache ffmpeg mp3splt su-exec tini

COPY nginx.conf /etc/nginx/nginx.conf
COPY cors.conf /etc/nginx/cors.conf
COPY proxy.conf /etc/nginx/proxy.conf
COPY store.conf /etc/nginx/store.conf
COPY store_policy.js /etc/nginx/store_policy.js
COPY clip_cache.js /etc/nginx/clip_cache.js

COPY index.html /data/nginx/

RUN mkdir -p /data/nginx/archive.org /data/nginx/phish.in /data/nginx/clips/v1 /data/nginx/clips/locks /data/nginx/clips/work \
    && chown nginx:nginx /data/nginx/archive.org /data/nginx/phish.in /data/nginx/clips/*
COPY --from=builder /relisten-clips /opt/relisten-clips
COPY --chmod=755 start.sh /opt/start.sh
# Reap orphaned BusyBox timeout helpers so start.sh only waits on the two services.
CMD ["/sbin/tini", "--", "/opt/start.sh"]
