# `tofu-server` — Rust-only composition

## Scope

One process that mounts the existing Rust owners without a Python backend:
HTTP transport/auth/native routes/SSE from `tofu-front-host`, one loopback
storage.v2 client from `tofu-storage-client`, the in-process push wake hub from
the front host push module, monotonic process lifecycle, and explicit manager/engine/
execution ports. Entry points: `compose` (`src/composition.rs`),
`run_serve`/`run_check` (`src/server.rs`), `src/execution_host/` (11 modules:
`mod`, `host`, `engine`, `task`, `ops`, `storage.rs` + `storage/headless.rs`,
`push_sink`, `compaction_worker`, `dag_pulse`, `direct_billing`, `error`), and
decomposed `src/native_execution/` (15 modules: `mod`, `execution_port`,
`task_port`, `start_request`, `task_control`, `task_abort_snapshot`,
`resident_control`, `mcp_and_workers`, `paper_build`, `personal_timer`,
`codex_oauth`, `headless_test`, `tests`, `tests_deliverables_and_swarm`,
`tests_resident_and_paper`). The binary is `src/bin/tofu_server.rs`.

`docs/ARCHITECTURE.md`, "Process boundaries & server composition
(`tofu-server`)", owns the composition decision. Do not duplicate route
tables here; routes remain owned by
`packages/tofu-front-rs/host/src/routes/`.

## Boundaries

- The server is always `standalone` (zero proxy): a named `TOFU_FRONT_UPSTREAM`
  is a typed configuration error, unclaimed paths return local `404`, and no
  code may spawn a Python process. `tests/server_binary.rs` and
  `tests/storage_backed_route.rs` enforce zero unexpected child processes and
  zero `libpython` mapping.
- `serve` acquires `<data root>/.server.lock` before binding, because
  `tofu-manager`, `tofu ctl`, and `stop.sh` identify the worker through that
  document. `TOFU_SKIP_LOCK=1` is the only bypass.
- Launchers speak `PORT` + `BIND_HOST`; `TOFU_FRONT_LISTEN` is the explicit
  override. A TLS request is refused, never downgraded to plaintext.
- `TOFU_STORAGE_CONNECTION_FILE` wins; otherwise
  `<data root>/native-storage-connection.json` is used when present. Both are
  the same selected authority; nothing opens a fallback store.
- `src/dispatch_effects.rs` is the `DispatchEffectPort` implementation: after a
  committed project-dispatch transition it starts L2 sessions through the one
  `NativeExecutionHost` with identity derived from `spawn_idempotency_key`,
  materializes the worker conversation through `conversation.create`, and
  aborts a parked worker by its conversation id. A node without a frozen model
  or a composition without storage returns a typed effect error; it never
  invents a model, a conversation or a second spawn.
- `src/execution.rs` is the resident task-execution boundary. The default port
  is unavailable and the `RequestGate` (installed into `FrontHost`) refuses the
  start/steer/abort surface with `503 execution_host_unavailable`. Keep the
  surface limited to endpoints that start or steer resident work; storage-only
  mutations and Rust-native domain execution must pass through.
- `src/storage.rs` opens exactly one authority client when
  `TOFU_STORAGE_CONNECTION_FILE` is set. Without it, `UnconfiguredStorage`
  returns `database_unavailable` for every route and
  `UnconfiguredCredentials` never synthesizes an identity. Never open a
  fallback store or switch backends.
- `src/manager.rs` reports the external `tofu-manager` supervisor; in-process
  restart/rollback is not implemented and must not be implied.
- The native `/api/push` socket authenticates through the front-host gate and
  shares the in-process `PushHub` with the native routes. The composition
  reports the current JSON-RPC lane availability in its boot report.

## Verification

```sh
cargo test --locked --offline -p tofu-server
make test-server
cargo clippy --locked --offline -p tofu-server --all-targets -- -D warnings
cargo fmt -p tofu-server -- --check
```

The black-box suite starts `tofu-server serve` on `127.0.0.1:0`, parses the
printed listener, exercises `/api/health`, local `404`s, the typed execution
`503`, and inspects `/proc` for children/Python mappings.
