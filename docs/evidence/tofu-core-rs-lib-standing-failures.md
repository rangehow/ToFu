# `cargo test -p tofu-core-rs --lib` standing failures

Baseline: `main` = `7163ff85e` (merged into `worker/asgn-8c0e2092d09c`). This document
records what the suite actually did on this host, why, and what fixed it, so future
regression reports can be trusted.

Run: `cargo test --offline -p tofu-core-rs --lib`

| # | Test | Location | Classification | Observation that decides it |
|---|------|----------|----------------|------------------------------|
| 1 | `os_sandbox::tests::linux_landlock_blocks_outside_writes_and_sensitive_reads` | `os_sandbox.rs:590` | `real_bug` | `ok_cmd.output().unwrap()` failed with `Os { code: 13, PermissionDenied }`. The child's `execve` was denied because `PreparedSandbox::prepare` builds the read+exec allowlist by *enumerating* `/`, and this host refuses `read_dir("/")`, collapsing the allowlist to nothing. |
| 2 | `project_files::tests::managed_references_use_live_scoped_reads_and_refuse_writes` | `project_files.rs:324` | `host_only` | `AcceptanceRefused { code: "inside_other_repository", message: "Project root .../data/scratch/.../project is a subdirectory of the Git repository /mnt/rangehow/github-recovery-2026-11/ToFu" }`. `TMPDIR` is inside the checkout, so this host cannot offer a project root outside every repository. |
| 3 | `project_files::tests::project_files_admit_only_explicit_calls_and_refuse_revoked_writes` | `project_files.rs:443` | `real_bug` | `RefusedBeforeEntry { reason: "The isolated project workspace is unavailable" }` — raised at `project_files.rs:123` when `ScopedFilesystem::open` failed. That call is `open_absolute(root)`, which began with `open("/", RDONLY\|DIRECTORY)` → `EACCES`. |
| 4 | `tests::download_publishes_only_a_complete_shared_file` | `tests.rs:374` | `real_bug` | `first download was not published: Finished { output: "Could not save data.bin: Permission denied (os error 13)", is_error: true }` — `upload_file` → `publish_file` → `install` → `open_absolute(target_parent)` → `open("/")` → `EACCES`. |
| 5 | `tests::home_command_binds_named_services_once_and_releases_at_exit` | `tests.rs:478` | `real_bug` | Output assertion failed because the child process never ran: same Landlock allowlist collapse as row 1, so the shell could not be executed at all. |
| 6 | `tests::home_workspace_command_pins_the_directory_and_lease_until_cancelled` | `tests.rs:806` (then `:834`) | `real_bug` | Fixture thread panicked on `open_workspace_directory(&peer_root, "").unwrap()` with `Os { code: 13, PermissionDenied }` — `open_workspace_directory` → `open_relative_directory` → `open_absolute` → `open("/")`. The later `:834` assertion failed only because the fake relay never answered. |
| 7 | `tests::run_command_uses_the_managed_scratch_and_refuses_when_it_is_unavailable` | `tests.rs:1420` | `real_bug` | `Error starting command: Permission denied (os error 13)` / `"error_kind":"spawn_failed"` — spawning the command failed inside `pre_exec`, i.e. the Landlock allowlist collapse of row 1, not the scratch directory. |
| 8 | `tests::run_command_uses_the_selected_workspace_directory_and_reports_its_address` | `tests.rs:975` | `real_bug` | Output assertion failed because the relayed workspace command could not execute — same Landlock allowlist collapse as row 1. |

Seven of the eight share two product defects and one is genuinely environmental:

- **Defect A (rows 1, 5, 7, 8)** — `PreparedSandbox::prepare` granted read+exec across `/`
  by enumerating it. When a parent cannot be listed it granted *nothing*, which denies
  `execve` too: a sandbox that cannot be configured silently bricked every command instead
  of degrading. Fixed by granting the well-known system roots individually
  (`SYSTEM_READ_ROOTS`) when a directory that must be enumerated cannot be listed.
- **Defect B (rows 3, 4, 6)** — `open_absolute` walked the workspace from `/` with
  `RDONLY|DIRECTORY` opens, so a host that lets the process traverse `/` but not read it
  failed every confined file operation with `EACCES`. Fixed by pinning the ancestors with
  `O_PATH` (search permission only) and keeping the final component a real descriptor,
  because callers `fchmod`/`fsync` it. The confinement guarantee is unchanged: every
  ancestor is still bound by descriptor.
- **Environment (row 2)** — cannot be satisfied here; guarded, see below.

## Host facts that condition this baseline

Identical across both full baseline runs before any edit, so these are deterministic
here, not load flakes. Every row below is traced to a syscall result rather than to timing.

```
TMPDIR=/mnt/rangehow/github-recovery-2026-11/ToFu/data/scratch/engine-3441379-27121114/bce8652d7f77
git -C /mnt/rangehow/github-recovery-2026-11/ToFu rev-parse --show-toplevel
  -> /mnt/rangehow/github-recovery-2026-11/ToFu
TMPDIR is under the repo toplevel: YES
/tmp writable: NOT WRITABLE (os error 13)
```

Direct syscall-level probes (compiled with `rustc`, run in the same sandbox as the tests):

```
open_directory("/")        -> Err((Some(13), PermissionDenied))   # O_RDONLY|O_DIRECTORY
open_directory("/usr")     -> Ok
open_directory("/mnt")     -> Err((Some(13), PermissionDenied))
read_dir("/")              -> Err((Some(13), PermissionDenied))
read_dir("/usr")           -> Ok(2)
opath+read        "/"      -> Ok("Ok")                            # O_PATH|O_DIRECTORY
opath+read     "/mnt"      -> Ok("Ok")
```

So `/` and `/mnt` are traversable but not readable, and `O_PATH` — unlike a read open —
still succeeds. That is the whole difference between defects A/B and a working host.

## Raw result before any change

```
test result: FAILED. 450 passed; 8 failed; 1 ignored; 0 measured; 0 filtered out; finished in 5.66s

failures:
    engine::tools::os_sandbox::tests::linux_landlock_blocks_outside_writes_and_sensitive_reads
    engine::tools::project_files::tests::managed_references_use_live_scoped_reads_and_refuse_writes
    engine::tools::project_files::tests::project_files_admit_only_explicit_calls_and_refuse_revoked_writes
    engine::tools::tests::download_publishes_only_a_complete_shared_file
    engine::tools::tests::home_command_binds_named_services_once_and_releases_at_exit
    engine::tools::tests::home_workspace_command_pins_the_directory_and_lease_until_cancelled
    engine::tools::tests::run_command_uses_the_managed_scratch_and_refuses_when_it_is_unavailable
    engine::tools::tests::run_command_uses_the_selected_workspace_directory_and_reports_its_address
```

Raw panic messages:

```
---- engine::tools::project_files::tests::project_files_admit_only_explicit_calls_and_refuse_revoked_writes stdout ----
panicked at packages/tofu-core-rs/src/engine/tools/project_files.rs:443:9:
RefusedBeforeEntry { reason: "The isolated project workspace is unavailable" }

---- engine::tools::os_sandbox::tests::linux_landlock_blocks_outside_writes_and_sensitive_reads stdout ----
panicked at packages/tofu-core-rs/src/engine/tools/os_sandbox.rs:590:38:
called `Result::unwrap()` on an `Err` value: Os { code: 13, kind: PermissionDenied, message: "Permission denied" }

---- engine::tools::project_files::tests::managed_references_use_live_scoped_reads_and_refuse_writes stdout ----
panicked at packages/tofu-core-rs/src/engine/tools/project_files.rs:324:10:
called `Result::unwrap()` on an `Err` value: AcceptanceRefused(AcceptanceRefusedError { code: "inside_other_repository", message: "Project root /mnt/rangehow/github-recovery-2026-11/ToFu/data/scratch/engine-3441379-27121114/bce8652d7f77/tofu-tools-managed-reference-read-3467140-2/project is a subdirectory of the Git repository /mnt/rangehow/github-recovery-2026-11/ToFu; Tofu prepares only whole folders and never changes an enclosing repository." })

---- engine::tools::tests::home_workspace_command_pins_the_directory_and_lease_until_cancelled stdout ----
thread '<unnamed>' panicked at packages/tofu-core-rs/src/engine/tools/tests.rs:806:70:
called `Result::unwrap()` on an `Err` value: Os { code: 13, kind: PermissionDenied, message: "Permission denied" }
thread 'engine::tools::tests::home_workspace_command_pins_the_directory_and_lease_until_cancelled' panicked at packages/tofu-core-rs/src/engine/tools/tests.rs:834:5:
assertion failed: matches!(result, ToolRun::RefusedBeforeEntry { reason } if reason.contains("absent-fixture-toolchain"))

---- engine::tools::tests::run_command_uses_the_selected_workspace_directory_and_reports_its_address stdout ----
panicked at packages/tofu-core-rs/src/engine/tools/tests.rs:975:5:
assertion failed: matches!(result, ToolRun::Finished { output, is_error: false } if
    output.starts_with(&format!("Node: home\nWorkspace: {address}\n")))

---- engine::tools::tests::home_command_binds_named_services_once_and_releases_at_exit stdout ----
panicked at packages/tofu-core-rs/src/engine/tools/tests.rs:478:5:
assertion failed: matches!(port.run(&call, &cancel), ToolRun::Finished {output, is_error: false}
    if output.contains("127.0.0.1:12345 127.0.0.1:12345"))

---- engine::tools::tests::download_publishes_only_a_complete_shared_file stdout ----
panicked at packages/tofu-core-rs/src/engine/tools/tests.rs:374:5:
assertion failed: matches!(port.run(&call(false), &cancel), ToolRun::Finished
    { is_error: false, .. })

---- engine::tools::tests::run_command_uses_the_managed_scratch_and_refuses_when_it_is_unavailable stdout ----
panicked at packages/tofu-core-rs/src/engine/tools/tests.rs:1420:13:
$ printf '%s' "$TMPDIR"
Error starting command: Permission denied (os error 13)
[exit code: -1]
[outcome: {"timed_out":false,"cancelled":false,"exit_code":null,"signal":null,"error_kind":"spawn_failed"}]
```

The `download_publishes_only_a_complete_shared_file` assertion now reports the actual
`ToolRun`, which is how defect B was identified:

```
first download was not published: Finished { output: "Could not save data.bin: Permission
denied (os error 13)", is_error: true }
```

## The one guarded fixture (row 2, `host_only`)

`managed_references_use_live_scoped_reads_and_refuse_writes` starts with:

```rust
let source = root.join("project");
if let Some(gap) = super::super::tests::repository_free_scratch_gap(&root) {
    eprintln!(
        "SKIPPED (host_only) managed_references_use_live_scoped_reads_and_refuse_writes: {gap}"
    );
    return;
}
```

`repository_free_scratch_gap` walks up from the fixture root looking for `.git`, mirroring
the product predicate it is standing in for (`mr_validate_repo_layout` refuses when the
discovered toplevel differs from the project root). The assertion is not relaxed and the
test is not deleted: on any host whose scratch is outside every checkout the fixture runs
exactly as before. Printed reason on this host:

```
SKIPPED (host_only) managed_references_use_live_scoped_reads_and_refuse_writes: the host
fixture root /mnt/rangehow/github-recovery-2026-11/ToFu/data/scratch/engine-3441379-27121114/
bce8652d7f77/tofu-tools-managed-reference-read-3534114-1 is inside the Git repository
/mnt/rangehow/github-recovery-2026-11/ToFu; Tofu prepares only whole folders and refuses a
project root that is a subdirectory of an enclosing repository (inside_other_repository)
```

## Regression test for defect B

`tests::workspace_walk_needs_only_search_permission_on_ancestors` creates a workspace
below a `0o111` (search-only) directory and asserts the confined walk still opens it.
Verified to fail without the fix:

```
thread 'engine::tools::tests::workspace_walk_needs_only_search_permission_on_ancestors'
panicked at packages/tofu-core-rs/src/engine/tools/tests.rs:67:5:
a traversable but unreadable ancestor refused the workspace:
Some(Os { code: 13, kind: PermissionDenied, message: "Permission denied" })
```

and to pass with it. Defect A is covered by the four existing sandbox/command tests above,
which cannot spawn a shell at all without the fallback.

## Progress

```
baseline                     450 passed; 8 failed; 1 ignored
+ landlock allowlist fallback 454 passed; 4 failed; 1 ignored
+ O_PATH ancestor pin         457 passed; 1 failed; 1 ignored
+ host-only guard             459 passed; 0 failed; 1 ignored
```

The single remaining `ignored` test is pre-existing and self-documenting:
`engine::serve::automation::skill_source::metadata::tests::installed_metadata_runtime_keeps_owned_tokens_off_argv_and_bounds_output ... ignored, requires the installed Node metadata runtime`.

## Not in scope, pre-existing on this host

`cargo test -p tofu-project` fails `--test managed_folder` (6 tests) with the same
`inside_other_repository` refusal, before any confined file operation runs: the refusal
comes from `mr_validate_repo_layout`, a pure function of `(root, toplevel, common)` that
opens nothing. Those are another crate's tests and were not modified.
