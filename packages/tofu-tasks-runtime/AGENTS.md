# Tasks runtime domains

## Scope

`packages/tofu-tasks-runtime/` owns the pure tasks-runtime domains: context
composition, cache tracking, tool dispatch, orchestrator and JSON-lines RPC. It
is embedded by the engine/server and exposed through its CLI.

Key entry points:

- `src/context_composer/` — providers, registry, sections, render and
  inspection.
- `src/tool_dispatch/` — tool argument admission and dispatch planning.
- `src/orchestrator/` — task orchestration policy.
- `src/cache_tracking/` — cache evidence and diagnostics.

## Boundaries

- This crate composes context and dispatch plans; it does not call a provider,
  execute a tool effect or write a Turn.
- The engine owns the round loop and effect settlement; the execution host owns
  task admission.
- Automatic context injections are registered before a provider/writer runs; no
  raw synthetic message bypass.
- A context section or dispatch policy change updates its contract and the
  owning `docs/modules/context_engineering.md` or `tools_execution.md`.

## Verification

```sh
cargo test --locked --offline --manifest-path packages/tofu-tasks-runtime/Cargo.toml
make test-engine
make test-contracts
```

## Module ownership

Every public module is named here: `cache_tracking`, `context_composer`,
`crypto`, `orchestrator`, `rpc`, `tool_dispatch`. A new runtime domain needs a
named submodule owner and a focused test; do not add a second provider or task
loop.
