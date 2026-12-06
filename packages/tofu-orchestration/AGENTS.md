# Orchestration

## Scope

`packages/tofu-orchestration/` owns orchestration definitions and runs: graph
compilation, loop engine, runtime, journal, recovery, adoption, events and chat
projection.

Entry points: `src/graph.rs`, `engine_runtime.rs`, `loop_engine.rs`,
`lifecycle.rs`, `journal.rs`, `recovery_runtime.rs`, `adoption.rs`,
`events.rs`, `chat_projection.rs`, `rpc.rs`.

## Boundaries

- This crate owns orchestration state and graph execution policy; task
  execution remains `tofu-execution-host`/`tofu-core-rs`, and durable state is
  in the storage authority.
- A run has one graph/definition identity; a resume uses the recorded journal,
  not a recompiled guess.
- A node transition is durable and idempotent; a failed node reports its typed
  cause.
- No second scheduler or event vocabulary.

## Verification

```sh
cargo test --locked --offline --manifest-path packages/tofu-orchestration/Cargo.toml
make test-server
make test-contracts
```
