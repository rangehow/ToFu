# Swarm

## Scope

`packages/tofu-swarm/` owns multi-agent swarm domains: planning/contracts,
DAG/lifecycle, execution, messaging, mailbox/result format, presentation,
registry, artifact store and recovery.

Entry points: `src/dag.rs`, `src/execution.rs`, `src/lifecycle_core.rs`,
`src/messages.rs`, `src/orchestrator_core.rs`, `src/recovery.rs`,
`src/presentation.rs`, `src/rpc.rs`.

## Boundaries

- Swarm is a coordination layer over ordinary tasks; it does not run a second
  model loop or task store.
- A child agent is an ordinary task with its own identity; no inherited human
  authority.
- A message/result has one durable identity; retries replay it.
- A failed child reports its typed cause; the parent integrates unaffected
  work without replaying the child.
- No hardware-derived worker cap; every accepted child starts.

## Verification

```sh
cargo test --locked --offline --manifest-path packages/tofu-swarm/Cargo.toml
make test-engine
make test-contracts
```
