# Rust storage.v2 client (`tofu-storage-client`)

`packages/tofu-storage-client/` (unified root Cargo workspace member) owns
application-side `storage.v2` transport, connection pooling, request policy,
and write-time credential redaction, embedded directly by `tofu-server`,
`tofu-front-host`, `tofu-server/src/execution_host/`, and `tofu-core-rs`. Backend selection
and connection policy live in `docs/STORAGE.md`.

## Key entry points (1-hop map)

- `src/client.rs`, `src/pool.rs`, `src/async_mux.rs`, `src/session.rs`,
  `src/cancel.rs`, `src/connection_file.rs` — `StorageV2Client`, idle-bounded
  connection pool, async multiplexer, and cancellable handshakes.
- `src/policy.rs` (+ `src/policy_tests.rs`), `src/contract.rs`, `src/semantics.rs` —
  request retry/timeout policy derived from `contracts/*.json`.
- `src/redaction.rs`, `src/model_routing_secrets.rs` — write-time `WriteRedactor`.
- `src/sql_session/` — decomposed SQL sidecar session & domain dispatch
  (14 modules: `mod`, `connector`, `request_dispatch`, `operation_catalog`,
  `account_auth`, `automation`, `conversation_scope`, `coordination_scope`,
  `desktop_and_knowledge`, `environments`, `orchestration_chat`,
  `research_scope`, `trading`, `tests`).

## Boundaries & invariants

- `src/cancel.rs` binds a socket for the whole authenticated exchange,
  including the `Hello` handshake; keep cold connects cancellable.
- Framing, message types, and the `Hello` token come from
  `tofu_contracts::storage_protocol`; never copy protocol types. Every policy
  constant comes
  from `contracts/*.json` via `src/contract.rs`; never restate constants by hand.
- Write-time credential redaction stays in `command()` (`WriteRedactor`,
  `src/redaction.rs`, `src/model_routing_secrets.rs`). `command()` refuses
  payloads with no redactor installed; production installs
  `install_credential_redaction`.
- Hardware never limits work: no host-sized pools, caps, or queues — the pool
  (`src/pool.rs`) bounds idle retention only.

## Verification

```sh
cargo test --locked --offline -p tofu-storage-client
cargo clippy --locked --offline -p tofu-storage-client --all-targets -- -D warnings
cargo fmt -p tofu-storage-client -- --check
```

`tests/client.rs` verifies framing and request policy; `tests/sql_sidecar_transport.rs`
exercises the real `tofu-sql-authority` SQLite transport.
