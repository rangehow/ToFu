# Core task domains

## Scope

`packages/tofu-tasks-core/` is the pure domain crate for task-level state that
is not the engine loop: system prompt, Turn trace, Request Inspector, snapshot
delta, wire fingerprint, model config/replay, policies/modes, delivery/events,
execution/rounds, runtime/workspace and lifecycle.

Entry points: the modules listed in `src/lib.rs`; the JSON-lines RPC surface is
`src/rpc.rs`. It is embedded by `tofu-core-rs`, the front host and the server.

## Boundaries

- Pure domain logic only. It does not open storage, call a provider, spawn a
  task or own a worker.
- The engine owns model/tool rounds (`tofu-core-rs/src/engine/`); the execution
  host owns live admission (`tofu-execution-host`).
- A policy or wire-fingerprint change is a contract change: update the owning
  contract/schema and the generated consumers.
- Do not add a second task store, event vocabulary or request-inspector feed.

## Verification

```sh
cargo test --locked --offline --manifest-path packages/tofu-tasks-core/Cargo.toml
make test-engine
make test-contracts
```

Tests are co-located with their modules; contract fixtures live in the crate
and in `tests/` only when a second owner consumes them.
