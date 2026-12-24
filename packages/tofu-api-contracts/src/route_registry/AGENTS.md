# `tofu-api-contracts` HTTP/WS Route Registry (`src/route_registry/`)

Parent crate guide: [`../../AGENTS.md`](../../AGENTS.md).

## Scope & boundaries

Hand-authored single source of truth for every Tofu HTTP and WebSocket route
registration, auth visibility (`public`), required OAuth/API scopes
(`required_scopes`), response contract, and native Rust owner mapping
(`docs/contracts/API_CONTRACT.md`).

> Isolated in `packages/tofu-api-contracts/` (moved from `tofu-contracts` so
> HTTP endpoint edits recompile only `tofu-api-contracts`, `tofu-front-host`,
> `tofu-server`, and `tofu-xtask` instead of the whole workspace).

- **Owns**: the 9 domain `ROUTES: &[RouteRegistration]` slices concatenated at
  compile time by `../route_registry.rs`.
- **Does not own**: OpenAPI component schemas (`../openapi_components.rs`),
  generated route tables (`../generated_api_v1.rs`), or HTTP handler code
  (`packages/tofu-front-rs/host/src/routes/`).

## Key entry points (1-hop map)

- `../route_registry.rs` — `RouteRegistration` struct, compile-time
  `DOMAIN_SLICES` concatenation into `ALL_ROUTES`, and lookup exports.
- 9 domain route registration modules in this directory:
  - `pages_and_auth.rs` — HTML pages, auth/login/sessions, users, server config,
    health/metadata.
  - `conversations.rs` — conversations, chat streaming, turns, context, memory.
  - `projects.rs` — project workspaces, Git lanes/landing, consultation, shared files.
  - `providers_and_billing.rs` — model providers, routing, OAuth, billing,
    pricing, experiments.
  - `channels_and_router.rs` — messaging channels, Global Router, myday, daily
    reports, subscription adapters.
  - `paper_and_research.rs` — academic paper builds, research foundry,
    translation, Overleaf.
  - `devices_and_mcp.rs` — desktop/mobile devices, pairing, MCP servers,
    resource fabric, browser extension, skills.
  - `media_and_knowledge.rs` — artifacts, slides, motion video, knowledge
    studio, search, media uploads.
  - `tasks_and_ops.rs` — tasks, scheduler, orchestrations, automations, agents,
    trading, database panel, logs, ops.

## Core data flow

1. Use `route` or `v4` in the owning domain. Always pass `Public` or a
   non-empty `Require(&[...])` (`Access::Authenticated` is retired; `concat_domain_routes`
   enforces this at compile time) and finish with `.handler(...)`.
   Set `.bridge()` or `.websocket()` explicitly where needed. For published
   operations use `.operation(...)`, overriding `.openapi_path(...)` for
   captures. Edit `contracts/api_v1.paths.yaml` and `../openapi_components.rs`
   when the OpenAPI surface changes.
2. Run `make contracts` (`packages/tofu-xtask/src/api_v1.rs`) to regenerate
   `../generated_api_v1.rs` (`OPERATIONS`) and `contracts/api_endpoint_index_v1.json`.
3. `packages/tofu-front-rs/host/src/authz.rs` enforces `public` and
   `required_scopes` directly from generated `OPERATIONS`; `make test-contract-wiring`
   verifies every indexed route resolves through authz and its native handler.

## Invariants & forbidden zones

- **Single scope authority**: never add a second auth/scope table in
  `tofu-front-host`; `authz.rs` reads exclusively from generated `OPERATIONS`.
- **Valid `owner` / `native_owner` paths**: every route names real native Rust
  route files under `packages/tofu-front-rs/host/src/routes/`.
- **Never hand-edit `../generated_api_v1.rs`**: always regenerate via
  `make contracts` and verify with `make contracts-check`.
- Add new domains to `DOMAIN_SLICES`. Its total length is computed at compile time.

## Verification

```sh
cargo test --locked --offline -p tofu-api-contracts
make contracts-check
make test-contract-wiring
```
