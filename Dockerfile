# syntax=docker/dockerfile:1.7

# Tofu runtime images are Rust-only. The Python application, its wheels and
# its dependency environments are retired; static frontend assets are built
# once by Node and the serving process is `tofu-server`.

FROM rust:1.100.0-bookworm AS rust-builder
RUN apt-get update \
    && apt-get install -y --no-install-recommends pkg-config libssl-dev \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /build
COPY . .
RUN cargo build --release --locked --features embedded-mimalloc \
      --manifest-path packages/tofu-db/Cargo.toml \
    && cargo build --release --locked \
      --manifest-path packages/tofu-server/Cargo.toml \
    && cargo build --release --locked \
      --manifest-path packages/tofu-mcp/Cargo.toml --bin tofu-mcp-host \
    && cargo build --release --locked \
      --manifest-path packages/tofu-sql-authority/Cargo.toml \
    && cargo build --release --locked \
      --manifest-path packages/tofu-tasks-runtime/Cargo.toml \
      --bin tofu-tasks-runtime-cli \
    && cargo build --release --locked -p tofu-cli -p tofu-manager

FROM node:22-bookworm AS frontend-builder
RUN apt-get update \
    && apt-get install -y --no-install-recommends chromium \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /build
COPY package.json package-lock.json .npmrc ./
RUN npm ci
COPY . .
COPY --from=rust-builder \
    /build/packages/tofu-tasks-runtime/target/release/tofu-tasks-runtime-cli \
    /usr/local/bin/tofu-tasks-runtime-cli
RUN TOFU_CHROMIUM=/usr/bin/chromium \
    TOFU_TASKS_RUNTIME_CLI=/usr/local/bin/tofu-tasks-runtime-cli \
    npm run build:frontend

FROM debian:bookworm-slim AS runtime-base
ARG TOFU_UID=10001
ARG TOFU_GID=10001
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl tini libgcc-s1 \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid "${TOFU_GID}" tofu \
    && useradd --uid "${TOFU_UID}" --gid "${TOFU_GID}" \
       --create-home --shell /usr/sbin/nologin tofu
WORKDIR /app
COPY --chown=tofu:tofu . .
COPY --from=frontend-builder --chown=tofu:tofu /build/static /app/static
COPY --from=rust-builder --chown=tofu:tofu \
    /build/packages/tofu-db/target/release/tofu-db \
    /app/packages/tofu-db/target/release/tofu-db
COPY --from=rust-builder --chown=tofu:tofu \
    /build/packages/tofu-db/target/release/libtofu_db.so \
    /app/packages/tofu-db/target/release/libtofu_db.so
COPY --from=rust-builder --chown=tofu:tofu \
    /build/packages/tofu-server/target/release/tofu-server \
    /app/packages/tofu-server/target/release/tofu-server
COPY --from=rust-builder --chown=tofu:tofu \
    /build/packages/tofu-mcp/target/release/tofu-mcp-host \
    /usr/local/bin/tofu-mcp-host
COPY --from=rust-builder --chown=tofu:tofu \
    /build/target/release/tofu \
    /app/target/release/tofu
COPY --from=rust-builder --chown=tofu:tofu \
    /build/target/release/tofu-manager \
    /app/target/release/tofu-manager
COPY --from=rust-builder --chown=tofu:tofu \
    /build/packages/tofu-sql-authority/target/release/tofu-sql-authority \
    /usr/local/bin/tofu-sql-authority
COPY --from=rust-builder --chown=tofu:tofu \
    /build/target/release/tofu \
    /usr/local/bin/tofu
COPY --from=rust-builder --chown=tofu:tofu \
    /build/target/release/tofu-manager \
    /usr/local/bin/tofu-manager
RUN mkdir -p /app/data/backups /app/logs /app/uploads \
    && chown -R tofu:tofu /app/data /app/logs /app/uploads
ENV PORT=15000 \
    BIND_HOST=0.0.0.0 \
    MALLOC_ARENA_MAX=8 \
    TOFU_SERVER_WORKER=1 \
    TOFU_MANAGED_BY=docker
EXPOSE 15000
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl -fsS http://localhost:15000/health/live || exit 1
ENTRYPOINT ["/usr/bin/tini", "--"]
CMD ["/app/packages/tofu-server/target/release/tofu-server", "serve"]

# API target: same Rust serving process without browser tooling.
FROM runtime-base AS api
USER tofu:tofu

# Worker target retains the historical compose name. Browser/media provider
# binaries are not bundled by this Rust-only image.
FROM runtime-base AS worker
USER tofu:tofu
