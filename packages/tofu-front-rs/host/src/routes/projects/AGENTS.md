# Project & Coordinator Routes (`packages/tofu-front-rs/host/src/routes/projects/`)

Parent guide: [`../AGENTS.md`](../AGENTS.md). Authority specs: [`docs/PROJECT_COORDINATION.md`](../../../../../../docs/PROJECT_COORDINATION.md), [`docs/PROJECT_DISPATCH_DAG.md`](../../../../../../docs/PROJECT_DISPATCH_DAG.md).

## Scope

HTTP endpoints for project registration, Coordinator bindings, task-board
progress projections, deliverables indexing, accountable pruning, manual
revival, and native Project Dispatch DAG control.

## 1-hop module map

- `coordination_read.rs` & `coordination_summary.rs` — owner-scoped board/wait-diagnostics reads, live open-question cross-checks, and failed/active worker summaries.
- `history_and_continuity.rs` — project conversation lists (rolling `canonicalProjectPath`/`_coordinatorSource` into owning projects) and authoritative `worker_job.active.list` liveness reconciliation (`orphaned` phase).
- `lead_deliverables.rs` — O(delta) watermark-indexed deliverables projection (`lead_deliverables_turn_facts_v1`).
- `progress_prune.rs` & `progress_revive.rs` — accountable board prune exits (`completed`+evidence / `cancelled`+reason; in-place conversion for limits/orphans) and audited owner 1-click revival (`POST /api/v4/project/coordination/progress/revive`).
- Dispatch & lifecycle handlers delegating to `crate::project_dispatch_service`.

## Verification

```sh
cargo test --locked --offline -p tofu-front-host --lib routes::projects::
cargo test --locked --offline -p tofu-front-host --test project_dispatch_dag
```
