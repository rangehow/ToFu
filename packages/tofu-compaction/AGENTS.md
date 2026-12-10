# Context compaction

## Scope

`packages/tofu-compaction/` owns the pure compaction engine: budgets, token
estimation, anchors, evidence/continuity, L1/L2 transforms, summary routing,
manual/scheduled pipeline state and receipts. It is a library crate (no RPC
surface); consumers are `tofu-core-rs` (engine) and `tofu-server` (manual
compaction).

Entry points: `src/tokens.rs`, `common.rs`, `anchor.rs`, `history.rs`,
`handoff.rs`, `continuity.rs`, `evidence.rs`, `manual.rs`, `methods.rs`,
`layer2_helpers.rs`, `orchestration_helpers.rs`, `pipeline_resume.rs`,
`prompt.rs`, `receipt.rs`, `summary_cost.rs`, `summary_evidence.rs`,
`summary_failure.rs`, `summary_policy.rs`, `wave2_compact.rs`.

## Boundaries

- This crate plans and applies compaction; the engine admits it
  (`packages/tofu-core-rs/src/engine/compaction.rs`) and the storage authority
  owns the durable Turn/archive state.
- A summary is not a second transcript: unresolved references point back to
  durable Turns.
- L1 removes only an admitted sent prefix; L2 records its covered range and
  loss in a receipt.
- A failed summary leaves the source context intact and returns a typed
  diagnostic; never silently drop history.
- No new arbitrary token/byte cap. Bounds come from the context contract or a
  correctness/liveness reason recorded in its owner.

## Verification

```sh
cargo test --locked --offline -p tofu-compaction
make test-engine
make test-contracts
```

The domain authority is `docs/CONTEXT_COMPACTION.md`; context assembly is in
`docs/modules/context_engineering.md`.
