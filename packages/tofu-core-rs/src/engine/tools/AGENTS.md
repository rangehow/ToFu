# Resident Engine Tool Runtime (`packages/tofu-core-rs/src/engine/tools/`)

Parent guide: [`../AGENTS.md`](../AGENTS.md).

## Scope

In-process tool execution, wire schema assembly, role-based capability policy,
and storage-backed coordination tools shared by `tofu-engine serve` and
`NativeExecutionHost`.

## 1-hop module map

- **Entry & schema surface**:
  - `mod.rs` — `ProductionToolPort`, causal wave target keys, tool dispatch, and post-edit diagnostics.
  - `surface.rs` — unified OpenAI function schemas, role prompt assembly, and `tool_wire_baseline_v1` self-healing.
  - `registry.rs` — tool metadata lookup and effect-class routing.
  - `tool_role_policy.rs` — `SessionRole` (`GlobalRouterL0`, `ProjectCoordinatorL1`, `AttendedCoordinator`, `Watchdog`, `TaskWorkerL2`, `Unspecified`), `HUMAN_GATE_TOOLS`, and `dag_worker_tool` capability matrix.
  - `tool_specifications.json` / `browser_specifications.json` — wire tool schemas.
- **Lead / Router / Watchdog / Supervision**:
  - `lead_inbox.rs` — level-triggered durable `lead.inbox.v1` upsert/drain and unified `deliver_or_coalesce_lead_wake` choke-point.
  - `coordination_runtime.rs` (and `coordination_runtime/workspace_atlas.rs`, `coordination_runtime_tests.rs`) — worker delegation (`delegate_project_work`), owner-scoped cross-project read-only root resolution & project directory summaries (`workspace_atlas.rs`), worktree prep, settlement & orphan reconciliation, `review_project_work`/landing, review loops, board revival, `send_project_message`, `request_user_decision`, `check_owner_standing_delegation`, and `restart_server`.
  - `router_channel_watchdog/` — Global Router (`router_routing.rs`, `router_projects.rs`, `router_governance.rs`), Watchdog (`watchdog_snapshot.rs`, `watchdog_signals.rs`, `watchdog_actions.rs`), cross-board view (`coordinator_boards.rs`), and channels (`channel_*.rs`).
  - `autonomy_dag_tools.rs` — agent-facing `emit_scoped_directive`, decision proposals/memos, `admit_dag`, `verify_dag_node`, and `topology_board`.
  - `conversation_supervision.rs` — 5 standard supervision primitives (`conversations_snapshot`, `conversation_tail`, `conversation_create`, `conversation_intervene`, `conversation_watch`) + watch backlog compaction.
  - `coordinator_board.rs` & `coordinator_report.rs` — `update_task_progress` and `report_to_user`.
- **Workspace, execution & coding kernel**:
  - `fs_ops.rs`, `managed_file_write.rs`, `file_effect_inspection.rs`, `checkpoint_git.rs`, `search.rs`, `search_multi_root.rs` — scoped filesystem reads/writes, parallel multi-root read search (`all_roots`), and git checkpoints.
  - `command.rs`, `command_background*.rs`, `command_services.rs`, `command_stdin.rs`, `pty_session.rs` — process-group reaped subprocesses, background commands, and PTY sessions.
  - `ast_parser.rs`, `lsp.rs`, `ptc_runtime.rs` — instant post-edit syntax/LSP diagnostics and programmatic tool execution.
- **Domain bridges**:
  - `domain_cli.rs` — in-process domain crate bridge (zero subprocess spawn).
  - `paper_studio.rs`, `browser.rs`, `computer_use.rs`, `mcp.rs`, `storage_tools.rs`, `human_guidance.rs`, `device_wait.rs`.

## Verification

```sh
cargo test --locked --offline -p tofu-core-rs --lib router_channel_watchdog::
cargo test --locked --offline -p tofu-core-rs --lib coordination_runtime_tests::
cargo test --locked --offline -p tofu-core-rs --lib autonomy_dag_tools::
```
