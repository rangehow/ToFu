# LLM dispatch engine

## Scope

`packages/tofu-llm-dispatch/` owns dispatch planning: slot scoring, contention,
retry state, cache settle, quota watch/recovery, discovery, outage policy,
context/cache affinity and the dispatch loop.

Entry points: the modules in `src/lib.rs`, especially `slot`, `slot_pool`,
`dispatch_policy`, `dispatch_loop`, `retry_state`, `quota_watch`,
`quota_recovery`, `cache_settle`, `catalog_sync` and `failure_policy`.

## Boundaries

- Policy only. Wire encoding/streaming belongs to `tofu-llm`; route selection
  belongs to `tofu-model-routing`; the engine consumes the plan.
- A retry never changes the owner, conversation, attempt or model identity.
- Quota waits are explicit admitted states with a reason/deadline; Stop and
  cancellation retire them.
- No per-request probe storm: a provider-wide failure is classified once and
  shared by waiters.
- Retry budgets/deadlines are fixed contract values, not tuned host-speed knobs.

## Verification

```sh
cargo test --locked --offline --manifest-path packages/tofu-llm-dispatch/Cargo.toml
make test-engine
```
