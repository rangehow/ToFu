# `tofu-front-host` HTTP Route Surface (`src/routes/`)

Parent crate guide: [`../../AGENTS.md`](../../AGENTS.md).

## Scope & boundaries

Owns Tofu's entire native Rust HTTP/SSE/WS domain route surface mounted by
`FrontHost` after `AuthGate` and `RequestGate`.

- **Owns**: O(1) prefix dispatch, domain request parsing & payload validation,
  storage-backed read/mutation handlers, `{data, meta}` / RFC 7807 / sync v3
  wire envelopes, conditional `ETag` (`304`) framing, and native outbound HTTP
  calls (`http_client.rs`).
- **Does not own**: TCP listener/TLS, authentication middleware (`../auth*.rs`),
  route scope definitions (owned by `packages/tofu-api-contracts/src/route_registry/`),
  or resident Turn execution loops (`packages/tofu-core-rs/src/engine/`).

## Key entry points (1-hop map)

- **Core plumbing**:
  - `mod.rs` — `NativeRoutes` state, `StorageV2Client` attachment, per-owner
    SSE wake registry, and domain exports.
  - `dispatcher.rs` — O(1) first-segment prefix match over `/api/v4/`, `/api/`,
    and root paths returning boxed per-domain futures; enforces `max_mutation_body_bytes`.
  - `storage_port.rs` (`RouteStore` trait), `envelopes.rs` (`{data, meta}`,
    RFC 7807 `problem+json`, single-pass `json_bytes_response`), `wire_helpers.rs`
    (weak `ETag`, query parsing, cached `SystemRandom`), `liveness.rs`, `multipart.rs`.
  - `http_client.rs` (+ `http_client/{canonical_chat,speech}.rs`) — native
    `reqwest` + `rustls` outbound client with SSRF guard & SSE streaming.
- **Recently decomposed & major domain subtrees**:
  - `devices/` (`mod`, `dispatch`, `node_registry`, `node_lifecycle`,
    `pairing_tokens`, `pairing_redeem`, `policy`, `poll`, `waits`, `wake`,
    `client_diag`, `desktop_release`, `distribution`, `fabric.rs` + `fabric/`).
  - `router/` (`mod`, `provision`, `bindings`, `model_routing`, `delegation_grants`,
    `delegation_history`, `instructions_portfolio`, `proactive_questions`,
    `watchdog_review`, `office_facts`, `office_facts_support`, `office_payroll`,
    `office_reports`, `tests`).
  - `resources_hub/` (`mod`, `snapshot`, `snapshot_infra`, `snapshot_services`,
    `snapshot_supply`, `charter_supply`, `custom_items`, `tests`) + `resources_hub_cloud.rs`.
  - `conversations/` (14 modules) & `conversations_ext/` (10 modules).
  - `tasks/` (8 modules), `paper/` (8 modules), `channels/` (11 modules),
    `projects/` (10 modules), `project_workspace/` (3 modules + `consultation/` &
    `integration/`), `motion/` (8 modules), `memory/` (5 modules),
    `automations/` (5 modules), `logs/` (5 modules), `scheduler/` (4 modules),
    `skills/` (4 modules), `oauth_ext/` (6 modules), `orchestrations_ext/` (4 modules),
    `research_ext/` (5 modules), `trading*.rs` (18 modules).

## Core data flow

1. `FrontHost` authenticates (`AuthGate`) and authorizes against generated
   `tofu_api_contracts::generated_api_v1::OPERATIONS`, then invokes `dispatcher.rs`.
2. `dispatcher.rs` matches the first path segment in O(1), enforces body size
   limits, and boxes the selected domain handler future (`RouteRequest`).
3. Handlers validate `AuthContext.owner_user_id` (`require_owner_id`), run
   storage RPCs via `RouteStore` (batching with `query_many` / `tokio::join!`),
   and return canonical envelopes (`envelopes.rs`) or SSE streams.

## Invariants & forbidden zones

- **Explicit owner identity**: never default or infer `owner_user_id`; fail
  closed with `401` when missing or non-positive.
- **Single scope & route authority**: adding/changing any route requires
  registering it in `packages/tofu-api-contracts/src/route_registry/` and
  running `make contracts`.
- **Non-blocking async**: never run blocking filesystem or synchronous storage
  I/O directly on the Tokio runtime; offload via `tokio::task::spawn_blocking`.
- **Bounded bodies & streaming**: never buffer SSE streams or large uploads in RAM.

## Verification

```sh
cargo test --locked --offline -p tofu-front-host
make test-api-core
make test-contract-wiring
```
