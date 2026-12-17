# `tofu-node` Command Executors (`src/commands/`)

Parent crate guide: [`../../AGENTS.md`](../../AGENTS.md).

## Scope & boundaries

Owns the single command dispatch table and every `desktop_node_v1` command
implementation executed locally on a paired Tofu node
(`docs/modules/remote_execution.md`).

- **Owns**: synchronous command dispatch (`dispatch`), streamed command runners
  (`start_run`), share-root project file/search/command executors (`project/`),
  desktop file/system/GUI automation, whitelisted egress HTTP & adapter sidecar
  supervision, access-only Codex login reads, device paper builds, and verified
  workspace transfers.
- **Does not own**: bridge polling & frame transport (`../poll.rs`, `../http.rs`),
  permission-tier admission & call deduplication (`../permissions.rs`, `../journal.rs`),
  or Home-side placement/routing (`packages/tofu-resource-fabric/`).

## Key entry points (1-hop map)

- `mod.rs` — `SYNC_COMMANDS`, `STREAMED_COMMANDS`, `LINK_COMMANDS`, `dispatch()`,
  `start_run()`, `ChunkSink`/`ExitSink`, and contract parity test
  (`every_contract_command_is_implemented`).
- `project/` — decomposed share-root project command suite (9 modules):
  - `mod.rs` (exports & share-root/freshness invariants), `roots.rs`
    (`resolve`, `shared_path`, symlink/traversal containment), `file_ops.rs`
    (snapshot-before-write & freshness-gated `list_dir`/`read_files`/`write_file`/
    `apply_diff`/`edit_file`), `search.rs` (`grep_search`, `find_files`),
    `ignore_globs.rs` (`.gitignore`/`.ignore` & glob dialect),
    `command_parser.rs` & `command_guard.rs` (`verify_project_command`,
    `start_project_run`), `semantics.rs`, `tests.rs`.
- `files.rs` — `desktop_{list,read,write,move,open}_file`, `desktop_open_app`
  (reads/listings stay inside share roots via `project::shared_path`).
- `exec.rs` — `desktop_run_command` and shared supervised process runner
  (`tofu node __supervise` process-group + Linux subreaper tree teardown).
- `gui.rs` + `gui/{keys,locate,macos,scaling,step,windows,x11}.rs` (+ `gui_tests.rs`) —
  `desktop_screenshot`, `desktop_gui_action`, `desktop_clipboard` and frame-checked
  `desktop_step`. Use the shared `tofu_contracts::desktop_step` validator before input.
- `egress.rs` + `egress/wire.rs` — `egress_http`, `egress_http_stream`, and
  public-page helpers (hardcoded subscription-provider host allowlist).
- `adapter.rs` — pinned SHA-256 loopback CLIProxyAPI sidecar (`adapter_*`).
- `codex_login.rs` — access-token-only `codex_login_read` (never returns refresh token).
- `paper.rs` — `paper_resolve` & device `paper_build` via `tofu_paper::build_runner`
  under the node's process supervisor.
- `system.rs` — cross-platform `desktop_system_info` (`/proc`, `sysctl`, Win32).
- `workspace_transfer.rs` + `workspace_transfer/execution_stop.rs` — verified
  `native_workspace` transfers & cancellation.

## Core data flow

1. `../poll.rs` verifies local node switches + Home permission ceilings
   (`../permissions.rs`) and records call-journal deduplication (`../journal.rs`).
2. Sync commands call `mod.rs::dispatch` returning one JSON result object;
   streamed commands call `mod.rs::start_run`, emitting chunks to `ChunkSink`
   and calling `ExitSink` exactly once; link commands (`paper_build`,
   `native_workspace::*`, cancellations) run via `../poll.rs` + `workspace_transfer.rs`.

## Invariants & forbidden zones

- **Zero trust in Home payloads**: every command re-validates roots, symlinks,
  command guards, and egress allowlists locally; server params never widen scope.
- **Snapshot-before-write & freshness gate**: `project/file_ops.rs` snapshots
  existing files to `<root>/.tofu/file-history/` and refuses stale writes.
- **Whole-tree process teardown**: `exec.rs` supervises every spawned process
  via `__supervise` so EOF/cancel/SIGKILL kills escaped descendants too.
- **Exact contract alignment**: every command in `contracts/` `x-command-tiers`
  must stay 1:1 with `SYNC_COMMANDS` / `STREAMED_COMMANDS` / `LINK_COMMANDS`.

## Verification

```sh
cargo test --locked --offline -p tofu-node commands
cargo test --locked --offline -p tofu-node
```
