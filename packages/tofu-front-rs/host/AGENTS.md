# Native HTTP/SSE/WS front door (`tofu-front-host`)

## Scope

`packages/tofu-front-rs/host/` (library `tofu-front-host`) owns Tofu's native
Rust HTTP/SSE front door, composed directly in-process by `packages/tofu-server/`
(zero Python backend or proxy):

- Listener bind, `/healthz`, and streaming static assets (`src/static_http.rs`:
  `GET`/`HEAD`, `tokio::fs`, Adler-32 strong `ETag`, `If-None-Match` /
  `If-Modified-Since` → `304`, single byte-range `206`/`416`).
- Single default-deny auth/authz gate (`src/auth.rs`, `src/auth_mode.rs`,
  `src/authz.rs`, `src/storage_auth.rs`, `src/credential.rs`).
- Zero-buffered storage-backed conversation SSE (`src/conversation_sse.rs`) and
  control-RPC bridge (`src/control_rpc.rs`, `contracts/control_rpc_v1.yaml`).
- Full `/api/v4/*` domain route surface via an **O(1) first-segment prefix
  dispatcher** (`src/routes/dispatcher.rs`).
- Native outbound HTTP/HTTPS & SSE client (`src/routes/http_client.rs`) and
  LLM wire protocol codecs (`src/llm_wire/`).

`packages/tofu-front-rs/host/src/push/` owns the in-crate WebSocket `PushHub` module.

## Module map (1-hop entry)

- **Core routing & transport infrastructure (`src/routes/`, `src/routes/AGENTS.md`)**:
  - `src/routes/mod.rs` — `NativeRoutes` state, shared `StorageV2Client` attachment (with production credential redaction), and domain module exports.
  - `src/routes/dispatcher.rs` — O(1) first-segment prefix match over `/api/v4/`, `/api/`, and root paths returning boxed per-domain futures (`RouteRequest`).
  - `src/routes/envelopes.rs` — RFC 7807 `application/problem+json` and canonical JSON response envelopes.
  - `src/routes/storage_port.rs` — `RouteStore` trait abstracting `StorageV2Client` for handlers and unit/integration tests.
  - `src/routes/wire_helpers.rs` — conditional weak `ETag` hashing (canonical ASCII-escaped JSON), query parsing, and wire formatting.
  - `src/routes/liveness.rs` — `/healthz`, boot/readiness, and liveness probes.
  - `src/routes/http_client.rs` (plus `src/routes/http_client/{canonical_chat,speech}.rs`) — native async `reqwest::Client` backed by `rustls` + `rustls-platform-verifier`, SSRF egress guard, SSE channel streaming, and owner-scoped provider resolution (zero subprocesses, zero credential exposure in argv).
- **Split domain subtrees (`src/routes/`)**:
  - `src/routes/conversations/` (14 modules: `chat_control`, `export_markdown`, `helpers`, `history_page`, `lifecycle_mutations`, `queue_and_branches`, `read_list`, `reference_export`, `settings_resolution`, `snapshot_projection`, `sync_projection`, `turn_artifacts`, `turn_mutations`, `usage_recovery_preview`) and `src/routes/conversations_ext/` (10 modules: `debug_messages`, `file_changes`, `live_guidance`, `managed_undo`, `managed_write_effect`, `plan_execute`, `stop`, `turn_attempt`, `turn_references`, `turn_submit`).
  - `src/routes/resources_hub/` (8 modules: `mod`, `snapshot`, `snapshot_infra`, `snapshot_services`, `snapshot_supply`, `charter_supply`, `custom_items`, `tests`), `src/routes/devices/` (`mod`, `dispatch`, `node_registry`, `node_lifecycle`, `pairing_tokens`, `pairing_redeem`, `policy`, `poll`, `waits`, `wake`, `client_diag`, `desktop_release`, `distribution`, `fabric.rs` + `fabric/`), and `src/routes/router/` (14 modules: `mod`, `provision`, `bindings`, `model_routing`, `delegation_grants`, `delegation_history`, `instructions_portfolio`, `proactive_questions`, `watchdog_review`, `office_facts`, `office_facts_support`, `office_payroll`, `office_reports`, `tests`).
  - `src/routes/paper/` (8 modules: `builds`, `documents`, `documents_open`, `folders_library`, `media_caches`, `notes_review`, `poll_lookup`, `synctex`), `src/routes/paper_pipeline/`, `src/routes/projects/` (10 modules), `src/routes/project_workspace/` (`consultation/`, `integration/`, `file_actions`), `src/routes/channels/` (11 modules), `src/routes/tasks/` (8 modules), `src/routes/motion/` (8 modules), `src/routes/memory/` (5 modules), `src/routes/automations/` (5 modules), `src/routes/logs/` (5 modules), `src/routes/oauth_accounts/`, `src/routes/oauth_ext/` (6 modules), `src/routes/orchestrations_ext/` (4 modules), `src/routes/providers_ext/` (3 modules), `src/routes/research_ext/` (5 modules), `src/routes/myday/`, `src/routes/scheduler/`, `src/routes/skills/`, `src/routes/swarm/`, `src/routes/browser/`, `src/routes/compat_llm/`, `src/routes/desktop_workspace/`, `src/routes/trading*.rs`.
  - Single-file domain routers in `src/routes/`: `activity`, `adapter`, `agents`, `artifacts`, `audio`, `auth_sources`, `billing`, `capabilities`, `client_log_relay`, `client_support`, `colab`, `config_surface`, `credentials`, `daily_report`, `database_panel`, `deflate`, `dispatch`, `fernet`, `folders`, `knowledge`, `licensing`, `local_serve`, `mcp`, `media`, `meta`, `mobile`, `model_intelligence`, `model_routing`, `oauth`, `proof`, `providers`, `research`, `rsa2`, `server_config`, `site_packs`, `slides`, `translate`, `turn_review`, `update`, `uploads`, `usage`, `user_context`, `users`, `video_upload`, `webhooks`.
- **LLM wire translation (`src/llm_wire/`)**:
  - `mod.rs`, `responses_inbound.rs`, `responses_outbound.rs`, `responses_replay.rs`, `sse_framer.rs`, `support.rs`.
- **Other top-level modules**: `src/frontend_bundle.rs`, `src/project_dispatch_service.rs`, `src/resource_egress.rs`.

## Critical invariants

- **Standalone Rust-only serving**: In `tofu-server`, unclaimed paths fail closed with local `404` (RFC 7807 on `/api/v4/*`), and missing storage fails closed with `503 database_unavailable`. Never introduce a fallback proxy to a Python process.
- **Single route-scope authority**: `src/authz.rs` reads `public` and `required_scopes` exclusively from generated `tofu_api_contracts::generated_api_v1::OPERATIONS` (`HEAD` falls back to `GET`; wrong method returns `405`). Never add a second scope table.
- **Explicit owner identity**: `src/storage_auth.rs` validates via `credential.validate` (`credential.touch` is best-effort). Every route passes the validated `AuthContext.owner_user_id` explicitly into `RouteStore`; never coerce `account_user_id` into an owner ID or fall back to a global owner.
- **Capability gate (`RequestGate`)**: Runs after authentication and before SSE/routes so `tofu-server` returns typed capability errors (e.g. `501`/`503`) rather than `404`.
- **Streaming & bounded bodies**: Never buffer SSE streams, large static files, or uploads in memory; JSON mutation bodies enforce explicit byte limits (`413` on overflow).
- **The served frontend names itself**: `src/frontend_bundle.rs` measures — through the renderer's own validator — which Vite manifest is rendering the shell, and projects it into `/api/health` (`frontend`) and `/api/ready` (`checks.frontend`). The `previous-manifest.json` fallback is a degradation, never a ready lifecycle (`ready:false` → `503`); digest drift against the slot's deploy receipt is named (`mismatch`) without stopping a process that serves a real published graph. Never report a served bundle without naming its digest.
- **Project-dispatch DAG (`src/project_dispatch_service.rs`)**: Plural `/api/v4/projects/*` DAG routes (`topology-board`, `decisions/*/resolve`, `memos/*/rework`, `directives/*/revoke`) run bounded head-CAS transactions (`MAX_HEAD_CAS_RETRIES = 8`), a 15 s `spawn_sweeper` for stale redline/worker recovery, and post-CAS `DispatchEffectPort` (`docs/PROJECT_DISPATCH_DAG.md`). Native 微信 QR login lives in `src/routes/channels/wechat.rs` and local OAuth token lookup in `src/routes/oauth_local_tokens.rs`.
- **Online API performance invariants**:
  - **Durable exact-invalidation daily payroll/cost projection** (`src/routes/router/office_payroll.rs`, shared with `src/routes/daily_report.rs`): persists compact per-owner day witnesses in `office.payroll.day_projection.v1` (`{owner_id}:{YYYY-MM-DD}`) validated by `(owner_id, dayStartMs, dayEndMs, pricingHash)` and per-conversation `(rev, updated_at)` stamps (skipping `msg_count == 0` and caching `rev == 0`; never TTL-based).
  - **Batched & concurrent storage reads**: prefer `routes.query_many(...)` + `tokio::join!` / `futures_util::future::join_all` over serial per-item storage loops in router and project coordination routes.
  - **Zero-clone turn projection**: `/sync` (`src/routes/conversations/sync_projection.rs`) and `/turns/history` (`src/routes/conversations/history_page.rs`) consume owned storage payloads and invoke `*_in_place` passes via `src/routes/conversations/snapshot_projection.rs` (`tofu-core-utils::turn_projection`, `tofu-conversation-sync::tool_results`).
  - **Compiled pricing & single-pass v4 envelopes**: `src/routes/pricing.rs` compiles static tables once (`OnceLock<CompiledPricingTable>` + `OnceLock<Value>` rate card) and exposes zero-alloc `compute_cost_struct`; `src/routes/envelopes.rs` (`json_bytes_response` taking `impl Into<Bytes>`) uses single-pass sorted JSON + ETag encoding when `If-None-Match` is absent while preserving the hash-only `304` fast path.
  - **Non-blocking async & scoped wakes**: offload `std::fs` in async route handlers to `tokio::task::spawn_blocking`, generate randomness via cached `ring::rand::SystemRandom` (`src/routes/wire_helpers.rs`), index task SSE wakes by `(owner_id, conv_id)` (`src/routes/mod.rs`, `src/routes/tasks/stream_and_replay.rs`), and batch ready outbound WebSocket frames with `socket.feed(...)` + single `socket.flush().await` (`src/push/socket.rs`).

## Verification

```sh
# All unit & integration suites in the unified root workspace
cargo test --locked --offline -p tofu-front-host

# Composed front-host + push + server API tests
make test-api-core
make test-api

# Endpoint coverage & execution gate audits
cargo test --locked --offline -p tofu-front-host --test native_routes_wave8
cargo test --locked --offline -p tofu-server --test execution_gate_audit
```

Integration suites under `tests/` (`static_serving.rs`, `conversation_sse.rs`,
`native_routes*.rs`, `frontend_served_manifest.rs`, `paper_build_route.rs`,
`project_dispatch_dag.rs`, `request_gate.rs`, `trading_*.rs`) pin wire parity and
auth/owner boundaries.
