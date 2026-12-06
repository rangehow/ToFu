# Native execution host

## Scope

`packages/tofu-execution-host/` is the resident task owner. It accepts
owner-scoped start/steer/abort operations, runs each accepted Turn on the
`tofu-core-rs` engine in its own OS thread, and exposes a typed boundary to the
front host and server composition.

Entry points:

- `src/host.rs` — `NativeExecutionHost`, `ExecutionHostPort`, live task map,
  terminal wait and shutdown.
- `src/ops.rs` — `StartRequest`, `SteerRequest`, `AbortRequest`, capability
  facts and operation identity.
- `src/storage.rs` — `NativeEngineConfig`, `NativeEnginePortsFactory` over the
  shared storage.v2 client.
- `src/engine.rs` — `CoreSessionLauncher`, `EnginePorts`, event tee.
- `src/task.rs` — task status, control and session reports.

## Boundaries

- Every operation carries an explicit `owner_user_id`; a foreign task reads as
  `task_not_found`.
- A duplicate start of the same attempt returns an idempotent receipt and never
  starts a second engine loop.
- Durable task/Turn/event state stays with the storage authority and
  `EventSink` owners. This crate keeps only the live control plane and compact
  settled receipts.
- The engine is `tofu-core-rs`; this crate does not implement model or tool
  policy.
- `BackgroundCommand` and `Event` are typed operations. A composition without
  the corresponding process/command registry returns a typed refusal; it never
  invents a background id or a second task store.
- No Python process or fallback exists in this crate.

## Verification

```sh
cargo test --locked --offline --manifest-path packages/tofu-execution-host/Cargo.toml
make test-execution-host
make test-server
```

`tests/native_host.rs` covers admission/control; `tests/storage_backed.rs`
covers the storage-backed attempt and settlement path. A change to the public
task route also runs `make test-api-core`.
