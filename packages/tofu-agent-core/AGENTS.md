# Agent core

## Scope

`packages/tofu-agent-core/` owns pure agent-core state: event registry, execution
budget/frontier accounting, execution-session FSM, run contract, progress
ledger, task runtime policies, fair lanes, push routing, native stdio protocol
and clock delivery.

Entry points: `src/session.rs` (ExecutionSession FSM), `events.rs`,
`budget.rs`/`budget_state.rs`, `frontier.rs`, `progress.rs`, `run_contract.rs`,
`policy.rs`, `push*.rs`, `native_protocol.rs`, `rpc.rs`.

## Boundaries

- Pure domain only: no provider transport, durable task store or HTTP server.
- Event names and payloads come from generated contracts; do not add a second
  event vocabulary.
- Budget accounting is not a hardware-derived admission cap; accepted work
  always starts.
- The execution host owns live task admission; the engine owns rounds.

## Verification

```sh
cargo test --locked --offline --manifest-path packages/tofu-agent-core/Cargo.toml
make test-engine
make test-server
make test-contracts
```
