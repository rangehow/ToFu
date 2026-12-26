# Project engine

## Scope

`packages/tofu-project/` owns the project shell/Git domain: command structure
and target analysis, dangerous/delete guards, Git scope and classification,
glob/grep translation, network/download intent, insertion conflict resolution,
managed folders, file write/undo journals and the native landing publisher.

Entry points:

- `src/command_structure.rs`, `command_targets.rs`, `dangerous_cmd.rs`,
  `delete_guard/`, `git_guard.rs`, `git_scope.rs` — command admission.
- `src/git_landing_engine/`, `landing_core.rs`, `landing_ops_core.rs` — landing
  preview/publication/recovery.
- `src/delivery_manifest.rs`, `src/delivery_harness.rs` — declarative
  `tofu.delivery.json` delivery state machine (`deliver`, `drain-delivery`,
  `delivery-status`, `validate-delivery-manifest`), coalesced release train, and
  structured `ResolverPacket` exception dispatch.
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
- The untracked `.project_sessions/` directory under `lib/` is this crate's
  live runtime undo store. Never delete it during cache cleanup.
- A rejected command/landing names its cause and leaves the workspace and
  durable rows unchanged.
- `land`/`recover-landing` first verify the running binary carries every
  declared `// landing-fix: <commit> <literal>` marker in `packages/tofu-project/src/`
  (caching per-literal binary scan counts once per process and excluding
  workspace `Cargo.toml`/`Cargo.lock` so unrelated edits never falsely wedge
  in-process `tofu-engine` or CLI landings). A `tool-stale` refusal names the
  missing fix; rebuild with `cargo build --locked --release -p tofu-project --bin
  tofu-project-cli`.
- `publication::land` / `tofu-project-cli land` is a fast, serialized atomic
  merge primitive by default (heavy `tofu.delivery.json` `verifyCmd` is opt-in
  via `--verify` / `LandOptions { verify: true, .. }`, serialized under
  `tofu-landing-verify.lock` with pre-verify staged-change checks). Runtime
  callers (`review_project_work`, Swarm, DAG) land directly through
  `publication::land` without writing to a driverless `tofu-merge-queue.json`
  or silently diverging onto `refs/heads/tofu/integration/*`.

## Verification

```sh
cargo test --locked --offline -p tofu-project
make test-project
make test-server
```

The landing workflow is `docs/modules/project_integration.md`; dispatch policy
is `docs/PROJECT_DISPATCH_DAG.md`.
