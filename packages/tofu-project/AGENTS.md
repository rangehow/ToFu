# Project engine

## Scope

`packages/tofu-project/` owns the project shell/Git domain: command structure
and target analysis, dangerous/delete guards, Git scope and classification,
glob/grep translation, network/download intent, insertion conflict resolution,
managed folders, file write/undo journals and the native landing publisher.

Entry points:

- `src/command_structure.rs`, `command_targets.rs`, `dangerous_cmd.rs`,
  `delete_guard.rs`, `git_guard.rs`, `git_scope.rs` — command admission.
- `src/git_landing_engine/`, `landing_core.rs`, `landing_ops_core.rs` — landing
  preview/publication/recovery.
- `src/file_write_journal.rs`, `file_undo_journal.rs`, `journal_core.rs` —
  project undo history (`project_sessions`).
- `src/dispatch_core.rs`, `dispatch_repo_core.rs`, `write_lease_arbiter.rs`,
  `topology_tracker.rs`, `dag_pump.rs` — project dispatch.
- `src/bin/` — `tofu-project-cli` and the `tofu-land` consumer.

## Boundaries

- This crate owns Git/project policy; it does not run a model loop, HTTP server
  or task execution.
- A Git write must be proven to target the task-owned worktree; a canonical or
  peer checkout is refused. Reads remain admitted.
- The landing publisher is the only writer of the target branch; it plans
  outside `index.lock`, revalidates under the lock and advances by
  compare-and-swap.
- `lib/.project_sessions/` is this crate's live undo store. Never delete it to
  clean Python residue.
- A rejected command/landing names its cause and leaves the workspace and
  durable rows unchanged.

## Verification

```sh
cargo test --locked --offline --manifest-path packages/tofu-project/Cargo.toml
make test-project
make test-server
```

The landing workflow is `docs/modules/project_integration.md`; dispatch policy
is `docs/PROJECT_DISPATCH_DAG.md`.
