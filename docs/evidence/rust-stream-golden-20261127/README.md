# Rust stream golden: verification boundary (2026-11-27)

## Scope and result

The fixture repair is canonical at `521e44ae` (the generator change itself is
`2aa21afb`). The checks below ran from clean task checkout
`5b60e2a04dca10f7db3d28ff723ac3dd5fe75853`; subsequent main commits were merged
only after the checks. This record does not claim that those later commits were
part of the observed test run.

**Rust test: not run; result unknown.** The remote wrapper still refused before
running Cargo, and a local fallback was not demonstrably safe. The observed
host uses a systemd user session rather than an identifiable Kubernetes
container: PID 1 is `systemd`, `/proc/self/cgroup` is a user/tmux scope, and
Kubernetes service-account and container markers were absent. However, an
already-running Tofu `server.py` with the canonical checkout as its working
directory was in the **same cgroup** as the test command. That observation does
not establish a safe off-production execution boundary. No local Cargo, Rust
build, installation, service restart, or service reconfiguration was run.

## Remote prerequisite recheck

Command and task-owned cache setup (the directory is inside this isolated
worktree and is not a shared checkout path):

```sh
task_scratch="$PWD/.tofu/stream-golden-911a3e95"
mkdir -p "$task_scratch/tmp" "$task_scratch/uv" \
  "$task_scratch/pip" "$task_scratch/xdg"
export TMPDIR="$task_scratch/tmp" UV_CACHE_DIR="$task_scratch/uv" \
  PIP_CACHE_DIR="$task_scratch/pip" XDG_CACHE_HOME="$task_scratch/xdg" \
  PYTHONPATH="$PWD" PYTHONDONTWRITEBYTECODE=1
.venv/bin/python3 scripts/remote_cargo.py -C packages/tofu-core-rs \
  test --offline --test stream_golden
```

Exit **125**; the wrapper explicitly reported that no Cargo command ran. The
four missing prerequisites were the same as in the preceding assignment:

1. Hope CLI unavailable on `PATH` and `HOPE_BIN` unset.
2. No token under `$HOPE_HOME_DIR/.hope` (`HOPE_HOME_DIR` unset).
3. Git common directory not on DolphinFS.
4. `zstd` available but not installed on DolphinFS.

The wrapper checks these before snapshotting or submitting. `125` is not a Rust
test result. Restore the prerequisites and run the **same wrapper command**
from an authorized environment; a future local fallback, even if separately
shown to be safe, would not replace that remote verification.

## Python-side observations

```sh
PYTHONPATH="$PWD" PYTHONDONTWRITEBYTECODE=1 \
  .venv/bin/python3 packages/tofu-core-rs/scripts/gen_stream_golden.py --check
# exit 0

PYTHONPATH="$PWD" PYTHONDONTWRITEBYTECODE=1 \
  .venv/bin/python3 -m pytest -q -p no:cacheprovider \
  tests/llm/test_core_rs_stream_fixture_inputs.py
# 3 passed, exit 0
```

The committed `stream_golden.json` SHA-256 was
`abb569e9ee376a3c5f3d9e652a06e3ec3e5edf1b3e04bef2a2997d117d9c7687`.
The generator check and fixture tests verify the Python oracle and preserved
fixture inputs; they do **not** execute the Rust parser or establish Rust parity.
Python was 3.12.2 and pytest was 9.1.1.

The first pytest attempt used a task-owned `TMPDIR` *inside* the source checkout
and failed at pytest configuration with exit 4: the storage safety guard
correctly refused to create a test authority inside the checkout. No tests ran
in that attempt. The retry used a newly created, automatically removed private
temporary root outside the checkout. Before retrying, a read-only check
confirmed that `pin_temporary_directory` would not replace that root with shared
scratch. The passing result above is from the retry; the guard was not changed.

For the wrapper and Python checks, `TMPDIR`, `UV_CACHE_DIR`, `PIP_CACHE_DIR`,
and `XDG_CACHE_HOME` were explicitly set to directories owned by this task.
`CARGO_HOME` and `CARGO_TARGET_DIR` remained unset; no Cargo command or Cargo
user-configuration write was performed. The explicit UV/PIP/XDG cache paths
were task-owned. The retry's private temporary directory was removed by its
owner on exit.
