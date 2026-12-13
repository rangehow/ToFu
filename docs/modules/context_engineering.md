# Context engineering

> **Cutover note (2026-12-07):** this map now names the Rust owners. The Python
> context composer and compaction package were deleted on 2026-12-04; their
> rationale remains in Git and in
> [`../RUST_REWRITE_EVIDENCE.md`](../RUST_REWRITE_EVIDENCE.md).

This domain turns durable conversation, project, memory, tool history and model
limits into bounded model messages. Durable transcript authority remains
[`../STORAGE.md`](../STORAGE.md); the domain does not own a second transcript.

## Current owners

| Concern | Owner |
|---|---|
| Context assembly, provider order, sections and tail carriers | `packages/tofu-core-rs/src/engine/` |
| Automatic injection registry, necessity and receipts | `packages/tofu-core-rs/src/engine/`, `sections.rs` |
| Snapshot selection, budget and final render | `packages/tofu-core-rs/src/engine/` |
| Request Inspector projection | `packages/tofu-core-rs/src/engine/`, `packages/tofu-tasks/src/wire_inspector.rs` |
| Compaction budgets, L1/L2 transforms, summaries and receipts | `packages/tofu-compaction/src/` |
| Automatic compaction admission and handoff | `packages/tofu-core-rs/src/engine/compaction.rs`, `session.rs` |
| Token estimation & budgeting | `packages/tofu-compaction/src/` |
| Message sanitization and lineage | `packages/tofu-core-utils/src/llm_sanitize/` |
| Working facts and long-term memory | `packages/tofu-memory/src/`, `docs/contracts/WORKING_FACTS.md` |
| Conversation message construction | `packages/tofu-tasks/src/message_builder.rs` |
| Provider request/replay | `packages/tofu-core-rs/src/`, `packages/tofu-core-rs/src/engine/provider_wire.rs` |

Contracts: `contracts/context_lineage_v1.schema.json`,
`contracts/model_context_v1.schema.json` and the generated wire contracts.
[`../CONTEXT_INJECTIONS.md`](../CONTEXT_INJECTIONS.md) owns injection
necessity/admission; [`../CONTEXT_COMPACTION.md`](../CONTEXT_COMPACTION.md)
owns compaction behavior.

## Assembly flow

1. The task receives an immutable view of authenticated conversation and
   project state.
2. The composer invokes declared providers in deterministic order behind one
   request deadline, records per-provider status/timing, and reuses the
   task-owned project-prefetch future. A late provider operates on a detached
   carrier and cannot mutate the task or prompt.
3. Memory prefetch selects bounded evidence; it does not mutate the transcript.
4. The token counter resolves the model-specific counter, with an explicit
   heuristic fallback when no exact counter exists.
5. Context-limit policy computes the usable input budget after output and
   safety reserves.
6. Compaction removes, folds or summarizes only through registered steps.
7. The final request body is built once. Budget pressure is telemetry only; it
   never appends a model message or creates an intervention note. Automatic
   compaction and final-wire admission are the capacity authorities.

## Cache-stable prefix

Runtime context never rewrites operator/user-authored base policy or canonical
tool declarations. The static prompt is assembled once per Turn composition;
per-round append refreshes only bounded tail blocks. Stable blocks keep their
position and bytes; a changed block appends a new version and a retraction
rather than editing consumed history.

Tail carriers include environment (cwd, is-git, platform, model), MCP/project
guidance, skills/memory, lifecycle recovery and multi-agent routing. A tool
schema budget may omit an optional tool; it never strips annotations from an
included tool.

MCP tools are search-only: no MCP schema, name or listing enters the wire
`tools` array or a composed block, so connecting or dropping a server never
changes the request prefix. Every connected tool stays in the task's executable
catalog; `search_tools` returns its schema on demand and `execute_tools` runs
it. Sub-agents inherit the parent executable catalog.

## Surface policy & dual-channel replay isolation (2026-12-13)

**Problem:** exposing rich-UI tool schemas (`publish_rich_response` expands over
1,100 schema lines) or UI-specific prompt prose to headless API, benchmark, and
delegated worker runs wastes prompt tokens, risks gateway tool-name cache
splits, and degrades benchmark adherence. Replaying prior-turn `tofu-ui` JSON
blocks verbatim into Turn N+1 also compounds input cost and distracts reasoning.

**Decision:** `SurfaceProfile` (`packages/tofu-core-rs/src/engine/tools/surface.rs`:
`Headless` | `InteractiveWeb` | `ChannelText`) is the single explicit policy
port over the shared execution spine. `Headless` (API, benchmarks,
`TaskWorkerL2`, `ProjectCoordinatorL1`, `Watchdog`) receives zero UI prompt
instructions and zero rich-UI tools. `InteractiveWeb` appends one compact,
byte-stable presentation guide and registers `publish_response_asset` and
`publish_rich_response` strictly as search-only deferred tools (zero eager wire
schema cost). `TurnEvidenceLedger` (`packages/tofu-core-rs/src/engine/evidence_ledger.rs`)
keeps rich source/media metadata off the model channel while assigning compact
`[S#]`/`[M#]` handles. At the universal wire boundary
(`packages/tofu-core-rs/src/canonical.rs::fold_rich_ui_blocks_for_replay`) and
context-ledger span write (`session.rs::ledger_span`), closed historical
`tofu-ui` blocks fold deterministically into a one-line semantic stub without
mutating durable Turn projections.

**Alternatives rejected:** forking separate headless and web agent loops
duplicates execution/compaction/recovery owners; keeping raw `tofu-ui` JSON in
model replay wastes tokens across every subsequent turn; advertising
`publish_rich_response` eagerly on the wire inflates every round's prefix.

## Automatic injection contract

Every automatic source is registered before a provider or chronological writer
can run. A raw synthetic message cannot bypass the registry. The registry owns:

- source identity and owner scope;
- necessity and deduplication;
- placement (prefix vs tail);
- retraction and supersession;
- bounded Inspector receipts.

A changed contract uses a scoped precedence notice; a memory no-match is
diagnostic only and never withdraws a fact. Optional project pages reach only
the owner/project-bound coordinator, not every worker. Missing or failed
optional sources add no model notice.

## Message mutation boundary

Completed chat tasks prepare their final model view before settlement and
publish it atomically with Turn terminal state. The next task validates owner,
lane, Turn witnesses, model/system/permission/experiment settings and
attachment availability before restoring it, then appends only the new suffix
through same-role merging.

Edits, fresh plans, incompatible policies, missing media and unsupported
recovery modes rebuild from authority, never from an unvalidated checkpoint.
A refused restore names the drifted policy fields; it does not silently relax
the witness. Text-only history may cross a route or effort change when every
other witness matches: old composer carriers are removed, current rules are
recomposed, provider reasoning/signatures/opaque items are stripped, and
model-specific wire latches are not restored.

## L1 sent-prefix admission

L1 compaction may remove only a sent prefix that the provider has already
consumed. The admission records the exact prefix boundary, provider/model route
and policy witness. A changed route, model or policy invalidates the admission;
the engine rebuilds the prefix instead of assuming it is portable. The latest
unconsumed tool batch is protected until a model response proves consumption.

## Compaction ownership

- L1 removes/folds admitted context; L2 stores a bounded summary and a covered
  Turn range.
- Every compaction produces a receipt with the source range, summary identity,
  policy witness and any loss.
- A summary is not a second transcript; unresolved references point back to
  durable Turns.
- Manual, scheduled and automatic compaction share the same pipeline and
  settlement path.
- A failed summary preserves the source context and reports a typed diagnostic;
  it does not silently drop history.

## Failure semantics

- A provider read timeout yields a typed status and does not mutate the task.
- A late provider result is discarded by carrier identity.
- Missing memory is not proof that a fact was deleted.
- A failed checkpoint restore rebuilds from authority and records why.
- A compaction failure leaves the pre-compaction view intact and surfaces a
  receipt.

## Verification

```sh
cargo test --locked --offline --manifest-path packages/tofu-tasks-runtime/Cargo.toml
cargo test --locked --offline --manifest-path packages/tofu-compaction/Cargo.toml
cargo test --locked --offline --manifest-path packages/tofu-memory/Cargo.toml
make test-engine
```

Recorded context/compaction fixtures live with their owning crate. Change the
contract first when a section, budget or receipt shape changes; do not pin a
private function location in a test.
