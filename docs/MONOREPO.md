# Monorepo and release boundaries

This repository is the single source authority for the Rust-only Tofu
application, its first-party crates, browser frontend, mobile/desktop clients,
and generated TypeScript SDK. Source location, installable package, and runtime
process remain distinct boundaries: sharing one Git repository does not pull
optional capabilities into unrelated binaries or processes.

## Unified Cargo workspace

Every first-party Rust crate lives in **one unified root Cargo workspace**
(`Cargo.toml` + single root `Cargo.lock`, MSRV `1.85`, edition `2021`):

- **42 workspace members**: 41 crates under `packages/` (indexed in
  [`PACKAGE_MAP.md`](PACKAGE_MAP.md)) plus the optional `plugins/tofu-trading`
  crate.
- **Zero per-crate standalone lockfiles**: `make check-rust-locks` fails if any
  `packages/**/Cargo.lock` or `plugins/**/Cargo.lock` appears and verifies
  offline metadata resolution against the root `Cargo.lock`.
- **Workspace exclusions**: `data` (runtime state) and `.tofu` (worktrees/local
  state) stay excluded so Cargo never captures runtime caches or linked
  worktrees.

## Owned artifacts

| Source owner | Binary / artifact | Runtime role | Version authority |
|---|---|---|---|
| `packages/tofu-cli/` | `tofu` | Unified operator CLI (`serve`, `ctl`, `doctor`, `inspect-conversation`, `bootstrap`, `manager`, `exec`) | root `VERSION` / crate `Cargo.toml` |
| `packages/tofu-manager/` | `tofu-manager` | Lifecycle supervisor, restart commit point, resident-service ownership, engine certification | crate `Cargo.toml` |
| `packages/tofu-server/` | `tofu-server` | Production HTTP/SSE/WS server composing `tofu-front-host`, in-crate `execution_host`, and `tofu-storage-client` | crate `Cargo.toml` |
| `packages/tofu-front-rs/host/` | `tofu-front-host` / library | O(1) prefix HTTP router, default-deny auth gate, conversation SSE, native `reqwest` client, WebSocket PushHub (`src/push/`), licensing (`src/licensing/`), and desktop domain (`src/desktop_domain/`) | crate `Cargo.toml` |
| `packages/tofu-server/src/execution_host/`, `packages/tofu-core-rs/` | `tofu-engine` / library | Resident task owner, agent rounds, checkpoints, settlement, `tools_catalog`, and in-process pure-Rust domain engines | crate `Cargo.toml` |
| `packages/tofu-tasks/`, `packages/tofu-runtime/` | libraries | Stateless task helpers plus checkpoint journals, lease control, goal handoff, and session/task terminal fence primitives | crate `Cargo.toml` |
| `packages/tofu-db/` | `tofu-db` | Personal default `storage.v2` authority (WAL, COW B+Tree, 9-domain Transaction IR, native gram-posting search projection, online GC/backup; zero `libtofu_db.so`) | crate `Cargo.toml` |
| `packages/tofu-sql-authority/` | `tofu-sql-authority` | `storage.v1` SQL authority for explicit SQLite override and multi-user PostgreSQL deployments | crate `Cargo.toml` |
| `packages/tofu-storage-client/` | library | Shared `storage.v2` client, request policy, and credential redaction wired across `tofu-server` and `tofu-front-host` (zero transitive `tofu-db` dependency) | crate `Cargo.toml` |
| `packages/tofu-harness-index/` | library | Standalone zero-unsafe (`#![forbid(unsafe_code)]`) COW-KV Unicode/CJK Okapi BM25 + pure-Rust HNSW vector ANN + RRF library crate | crate `Cargo.toml` |
| `packages/tofu-contracts/` | library | Generated Serde types & `OPERATIONS` metadata consumed by `tofu-front-host`, `tofu-server`, and `tofu-storage-client` | crate `Cargo.toml` |
| `packages/tofu-xtask/` | `tofu-xtask` | Build/CI generator for checked-in contract artifacts, `docs/PACKAGE_MAP.md`, and `docs-paths` hygiene gate | crate `Cargo.toml` |
| `packages/tofu-project/` | `tofu-project-cli` | Project command guards, workspace guards, and Green Spine landing authority | crate `Cargo.toml` |
| `packages/tofu-mcp/`, `packages/tofu-overleaf-mcp-rs/` | `tofu-mcp-host`, `tofu-overleaf-mcp` | Native MCP host over `rmcp` and isolated Overleaf artifact lease server | crate `Cargo.toml` |
| `packages/tofu-search/rust/` | `tofu-search-cli`, `tofu-search-mcp`, `tofu-search-gateway` | Async Rust web search, readability extraction, safety guard, and stdio MCP runtime | crate `Cargo.toml` |
| `packages/tofu-node/`, `packages/tofu-resource-fabric/` | `tofu-node`, `tofu-fabric` | Multi-device peer node client and 5D placement / `tofu://` workspace fabric | crate `Cargo.toml` |
| `packages/tofu-front-rs/host/src/licensing/` | module | Offline Ed25519 commercial licensing and tier entitlement authority | crate `Cargo.toml` |
| `plugins/tofu-trading/` | plugin crate | Optional historical replay & trading domain; isolated to `tofu.trading` records, never imported by core | crate `Cargo.toml` |
| `clients/typescript/` | `@rangehow/tofu-sdk` | Public TypeScript v4 API & SSE streaming SDK | root `VERSION` / `package.json` |
| `frontend/`, `browser_extension/`, `desktop/`, `android/`, `ios/` | Web UI, extension, native apps | First-party browser, desktop (`Tofu-*`), and mobile clients | root `VERSION` / client manifests |

## Release and packaging boundaries

- **Production binaries**: `make build-native` compiles all production Rust
  binaries into the unified `target/release/` directory (`tofu`, `tofu-manager`,
  `tofu-sql-authority`, `tofu-engine`, `tofu-server`, `tofu-mcp-host`,
  `tofu-project-cli`, `tofu-overleaf-mcp`, and `tofu-db --features embedded-mimalloc`).
- **Linux `tofu-db` musl-static link**: Musl release archives pin
  `-C target-feature=+crt-static -C relocation-model=static` and reject any ELF
  binary that still carries a `PT_INTERP` header (avoids static-PIE faults on
  Ubuntu 22.04 `musl 1.2.2`).
- **Desktop bundles**: `Tofu-*` is the single desktop release family (every
  install joins servers as a peer node by pairing, owner decision 2026-11-15)
  and bundles the complete `contracts/` directory at its runtime resource root.
- **Version alignment**: `vX.Y.Z` tags match root `VERSION` and align native
  binaries and `@rangehow/tofu-sdk`. Never rewrite published release tags.
- **Core / plugin boundary**: Core crates never import `tofu-trading` or private
  overlays; optional overlays integrate through declared extension/bundle seams
  ([`PUBLIC_CORE.md`](PUBLIC_CORE.md)).

## Checkout path policy

The canonical checkout basename is `tofu`. Runtime code derives the repository
root dynamically and never embeds developer-machine paths. Project-local
`.tofu/` state remains untracked. When moving a checkout, repair linked
worktrees with `git worktree repair` and relink stored project paths through
the `project.relink` operation. Legacy `chatui` filenames or compatibility env
names exist solely so existing installations keep upgrading cleanly.

## Verification

```bash
make check-rust-locks   # single root Cargo.lock, offline metadata check
make build-native       # compile all production release binaries
make test               # fast core workspace tests
make test-full          # all workspace crates in unified Cargo workspace
make test-frontend      # frontend generated assets, i18n, and Vitest
make test-sdk           # build and test clients/typescript (@rangehow/tofu-sdk)
make ci                 # fmt, locks, package-map, docs-paths, architecture, guardrails, contracts, full workspace
```

See [`RUST_BUILDS.md`](RUST_BUILDS.md) for local offline build rules and
[`OPENSOURCE_RELEASE.md`](OPENSOURCE_RELEASE.md) for public export boundaries.
