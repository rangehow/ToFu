# `cargo test -p tofu-core-rs --lib` standing failures

Baseline: `main` = `7163ff85e` (merged into `worker/asgn-8c0e2092d09c`). Nothing in this
document changes product behaviour; it records what the suite actually does on this host so
future regression reports can be trusted.

Run: `cargo test --offline -p tofu-core-rs --lib`

## Raw result (before any change)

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

## Raw panic messages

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

## Host facts that condition this baseline

Reproduced serially as well as in parallel, so these are not load flakes.

```
TMPDIR=/mnt/rangehow/github-recovery-2026-11/ToFu/data/scratch/engine-3441379-27121114/bce8652d7f77
git -C /mnt/rangehow/github-recovery-2026-11/ToFu rev-parse --show-toplevel
  -> /mnt/rangehow/github-recovery-2026-11/ToFu
TMPDIR is under the repo toplevel: YES
/tmp writable: NOT WRITABLE (os error 13)
```

Two host facts explain the two error families:

1. `TMPDIR` is a directory **inside** the canonical checkout, so every fixture built from
   `std::env::temp_dir()` has a project root that is a subdirectory of the enclosing Git
   repository, which Tofu correctly refuses (`inside_other_repository`).
2. `/tmp` and the scratch mount reject writes/spawns (`os error 13`, `spawn_failed`), so
   fixtures that shell out or rely on `/tmp` cannot run here.

Classification and the guards/fixes live in the sections below.
