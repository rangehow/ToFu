# Task handlers

## Scope

`packages/tofu-tasks-handlers/` owns task-facing pure domain logic: segments,
conversation message builder, tool display, stream handler, LLM fallback,
commit round, executor and manager domains.

Entry points: the modules in `src/lib.rs`; the JSON-lines RPC surface is
`src/rpc.rs`. It is embedded by the engine/server and exposed through the
`tofu-tasks-handlers-cli` daemon.

## Boundaries

- Handlers project or prepare task data; they do not own the durable task
  store, provider transport or tool effect settlement.
- The engine owns the round loop (`tofu-core-rs/src/engine/`); the execution
  host owns live admission.
- A handler error preserves its typed cause; it does not collapse an authority
  failure into a schema error.
- Do not add a second event vocabulary or conversation message array; use the
  generated contracts.

## Verification

```sh
cargo test --locked --offline --manifest-path packages/tofu-tasks-handlers/Cargo.toml
make test-engine
make test-contracts
```
