# Resident Engine Serve Runtime (`packages/tofu-core-rs/src/engine/serve/`)

Parent guide: [`../AGENTS.md`](../AGENTS.md).

## Scope

Owns the resident `tofu-engine serve` job claim loop, attempt bootstrapping,
durable storage adapters, native Agent Swarm orchestration, external CLI
sessions, and research/automation worker jobs.

## 1-hop module map

- `execute_job.rs` — top-level worker job dispatcher (`conversation-attempt`, `planner`, `research-*`, `orchestration`, `automation`, `swarm`, `trading-replay`, `scheduled_compaction`), idle-queue & Lead Inbox sweeps, and terminal settlement hooks.
- `bootstrap_turn.rs` — conversation hydration, role/binding resolution, provider/fallback chain compilation, and restart successor handoff (`try_dispatch_restart_successor`).
- `adapters.rs` — `StorageV2DurableStore`, `LiveProjection`, turn-control token stripping (`[SILENT]`, `[END_TURN: ...]`), and artifact offloader.
- `swarm_native.rs` — native multi-project Agent Swarm (`spawn_agents` / `manage_agents`), Kahn dependency DAG, isolated worktrees, and external CLI failover.
- `antigravity.rs` / `external_runtime.rs` — external agent CLI adapters (`codex_app_server`, `claude_code`, `opencode_acp`) with `ACP_CONNECT_LIVENESS_DEADLINE` and lossless `FallbackToNative`.
- `research_*.rs` — resident paper/research pipeline worker jobs (`research_document.rs`, `research_harvest.rs`, `research_ideate.rs`, `research_survey_map.rs`, `research_discovery_search.rs`, `research_review.rs`).
- `automation.rs` & `automation/` — declarative automation worker execution.
- `durable_wake.rs` & `integration.rs` — durable queue wakeups, worker deferrals, and integration handoffs.

## Verification

```sh
cargo test --locked --offline -p tofu-core-rs --lib engine::serve::
cargo test --locked --offline -p tofu-engine-e2e
```
