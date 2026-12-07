# syntax=docker/dockerfile:1.7

# Tofu runtime images are Rust-only. All production binaries are built from the
# single unified root Cargo workspace into /build/target/release/.

FROM rust:1.100.0-bookworm AS rust-builder
RUN apt-get update \
    && apt-get install -y --no-install-recommends make pkg-config libssl-dev \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /build
COPY . .
RUN make build-native

FROM node:22-bookworm AS frontend-builder
RUN apt-get update \
    && apt-get install -y --no-install-recommends chromium \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /build
COPY package.json package-lock.json .npmrc ./
RUN npm ci
COPY . .
COPY --from=rust-builder \
    /build/target/release/tofu-tasks-runtime-cli \
    /usr/local/bin/tofu-tasks-runtime-cli
RUN TOFU_CHROMIUM=/usr/bin/chromium \
    TOFU_TASKS_RUNTIME_CLI=/usr/local/bin/tofu-tasks-runtime-cli \
    npm run build:frontend

FROM debian:bookworm-slim AS runtime-base
ARG TOFU_UID=10001
ARG TOFU_GID=10001
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl git tini libgcc-s1 \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid "${TOFU_GID}" tofu \
    && useradd --uid "${TOFU_UID}" --gid "${TOFU_GID}" \
       --create-home --shell /usr/sbin/nologin tofu
WORKDIR /app
# Copy only runtime-required static assets, data files, contracts and lifecycle scripts.
COPY --chown=tofu:tofu VERSION index.html .env.example supervisor.sh stop.sh restart_15000.sh ./
COPY --chown=tofu:tofu lib /app/lib
COPY --chown=tofu:tofu contracts /app/contracts
COPY --chown=tofu:tofu deploy /app/deploy
COPY --chown=tofu:tofu scripts/native-lifecycle-cli.sh /app/scripts/native-lifecycle-cli.sh
COPY --from=frontend-builder --chown=tofu:tofu /build/static /app/static
COPY --from=rust-builder --chown=tofu:tofu \
    /build/target/release/tofu \
    /build/target/release/tofu-manager \
    /build/target/release/tofu-server \
    /build/target/release/tofu-engine \
    /build/target/release/tofu-db \
    /build/target/release/libtofu_db.so \
    /build/target/release/tofu-sql-authority \
    /build/target/release/tofu-mcp-host \
    /build/target/release/tofu-project-cli \
    /build/target/release/tofu-overleaf-mcp \
    /app/target/release/
RUN ln -sf /app/target/release/tofu /usr/local/bin/tofu \
    && ln -sf /app/target/release/tofu-manager /usr/local/bin/tofu-manager \
    && ln -sf /app/target/release/tofu-server /usr/local/bin/tofu-server \
    && ln -sf /app/target/release/tofu-engine /usr/local/bin/tofu-engine \
    && ln -sf /app/target/release/tofu-db /usr/local/bin/tofu-db \
    && ln -sf /app/target/release/tofu-sql-authority /usr/local/bin/tofu-sql-authority \
    && ln -sf /app/target/release/tofu-mcp-host /usr/local/bin/tofu-mcp-host \
    && ln -sf /app/target/release/tofu-project-cli /usr/local/bin/tofu-project-cli \
    && ln -sf /app/target/release/tofu-overleaf-mcp /usr/local/bin/tofu-overleaf-mcp \
    && mkdir -p /app/data/backups /app/logs /app/uploads \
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
CMD ["/app/target/release/tofu-server", "serve"]

# API target: same Rust serving process without browser tooling.
FROM runtime-base AS api
USER tofu:tofu

# Worker target retains the historical compose name.
FROM runtime-base AS worker
USER tofu:tofu
CMD ["bash", "/app/deploy/docker/start.sh"]
