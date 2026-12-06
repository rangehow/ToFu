# Scheduler

## Scope

`packages/tofu-scheduler/` owns scheduled tasks and timers: calendar/cron
parsing, authority, executor, manager, proactive checks, process runner and
tool definitions.

Entry points: `src/cron.rs`, `calendar.rs`, `authority.rs`, `executor.rs`,
`manager.rs`, `proactive.rs`, `process_runner.rs`, `rpc.rs`.

## Boundaries

- This crate owns scheduling policy; task execution is the execution host's
  job.
- A scheduled occurrence has a stable identity; a retry replays its receipt,
  not the side effect.
- A missed/blocked occurrence is recorded with a reason; it is not silently
  skipped.
- Timers use the product clock abstraction in tests; no wall-clock sleeps in
  the scheduler owner.

## Verification

```sh
cargo test --locked --offline --manifest-path packages/tofu-scheduler/Cargo.toml
make test-server
make test-contracts
```
