# `tofu-core-rs` Execution Engine (`src/engine/`)

Parent crate guide: [`../../AGENTS.md`](../../AGENTS.md).

## Scope & boundaries

Owns the pure-Rust resident Turn execution loop (`tofu-engine serve`),
provider streaming transport, native tool dispatch, checkpoint/crash recovery,
and private loopback `command_control_v1` control server (`docs/modules/task_engine.md`).

- **Owns**: sans-IO round/settlement/steer/fallback/compaction policy,
  `session.rs` execution loop, `ports.rs` I/O traits, `storage_v2/` adapter,
  `provider_wire.rs` streaming client, `resident/` control server, `serve/`
  daemon & job runners, and `tools/` built-in tool adapters.
- **Does not own**: public HTTP/SSE routes (`packages/tofu-front-rs/host/`),
  `tofu-server` process composition (`packages/tofu-server/src/execution_host/`),
  or durable storage internals (`packages/tofu-db/`, `packages/tofu-sql-authority/`).

## Key entry points (1-hop map)

- **Core loop & sans-IO policy**:
  - `mod.rs`, `types.rs`, `ports.rs` (`ProviderPort`, `ToolPort`, `DurableStore`,
    `EventSink`, `ApprovalGatePort`), `session.rs` (+ `session/attended_tool_budget.rs`).
  - `abort.rs`, `cancel.rs`, `cancel_cause.rs`, `settlement.rs`, `tool_effect.rs`,
    `tool_repair.rs`, `fallback.rs`, `steer.rs`, `checkpoint.rs`, `compaction.rs`,
    `context.rs`, `cost.rs`, `redaction.rs`, `intent_stall.rs`, `stop_attribution.rs`,
    `events.rs`, `evidence_ledger.rs`, `ledger_runtime.rs`.
- **Provider & storage transport**:
  - `provider_wire.rs`, `provider_adapters.rs`, `provider_routing.rs`, `oauth.rs`.
  - `storage_v2.rs` + `storage_v2/{binding,headless}.rs` — `StorageV2DurableStore`.
- **Resident daemon, control & crash recovery**:
  - `serve.rs` + `serve/` (25+ domain runners: `execute_job`, `bootstrap_turn`,
    `automation/` (12 modules), `swarm_native`, `project_file_worker`,
    `project_consultation`, `research_*`, `scheduled_compaction`, `antigravity`,
    `signals_and_leases`, `restart_forensics`).
  - `resident/` (9 modules: `mod`, `control_server`, `control_client`,
    `active_turns`, `background_handles`, `endpoint_auth`, `human_gates`,
    `swarm_registry`, `tests`).
  - `recovery.rs`, `process_recovery.rs`, `restart_drain.rs`, `replay.rs`.
- **Built-in tool adapters (`tools/`)**:
  - `tools/mod.rs`, `tools/registry.rs`, `tools/domain_cli.rs` (15 linked
    pure-Rust domain crates in-process, zero subprocess spawn), `tools/command*.rs`,
    `tools/fs_ops.rs`, `tools/managed_file_write.rs`, `tools/coordination_runtime.rs`,
    `tools/ptc_runtime.rs`, `tools/mcp.rs`, `tools/browser.rs`, `tools/paper_*.rs`,
    `tools/research_*.rs`, `tools/media_*.rs`, `tools/working_facts*.rs`.
  - `tools/web/` (decomposed 8 modules: `mod`, `http_wire`, `http_fetch`,
    `extract`, `fetch_tool`, `search_tool`, `tests_archive_and_recovery`,
    `tests_search_and_extract`).
  - `tools/router_channel_watchdog/` (decomposed 10 modules: `mod`,
    `router_projects`, `router_routing`, `router_governance`, `channel_threads`,
    `channel_send`, `channel_outbox`, `watchdog_snapshot`, `watchdog_signals`,
    `watchdog_actions`).

## Core data flow

1. `serve.rs` binds `resident::CommandControlServer` (`127.0.0.1:0`), publishes
   the `0600` control file, and runs `claim_horizon` / `worker_watch` / `claim_next`.
2. Each claimed attempt spawns its own OS thread entering `serve/execute_job.rs`
   -> `session::run_with_runtime`, coordinating `provider_wire` streaming,
   `tools` dispatch, steer injection, checkpoints, and compaction.
3. Mutating tools commit durable `tool_effect` intent barriers before entry;
   `settlement.rs` commits terminal state once before publishing events.

## Invariants & forbidden zones

- **Hardware never limits work**: spawn one OS thread per accepted Turn and per
  concurrent web batch item — never add CPU/RAM thread-pool caps or semaphores.
- **Commit-then-publish settlement**: terminal Turn state is monotonic and
  committed durably before SSE publication; never invent a second settlement path.
- **Fail-closed crash recovery**: checkpoint adoption requires verified dead
  source-process proof (`recovery.rs`, `process_recovery.rs`).
- **SSRF & credential safety**: `tools/web/` checks forbidden IPs on every hop;
  `redaction.rs` scrubs credentials before settlement.

## Verification

```sh
cargo test --locked --offline -p tofu-core-rs
make test-engine
make test-engine-recovery
```
