# Coordinator board synthetic performance evidence

The `rework_sqlite_61_pairs*.json` files contain **only synthetic fixture
measurements**, not production logs or real conversations. The earlier files
compare `main`, `fixed` and `changed` in a rotating triplet. The four-arm file
adds `pre_reuse`, the immediately preceding rework's progress-evidence module,
recovered with its recorded SHA-256 in `pre_snapshot_progress_evidence.txt`.
Each arm runs against the same process, SQLite authority and synthetic fixtures.
The pinned historical Coordinator modules are loaded from Git; all other modules
and fixtures are current. These are controlled module-level comparisons, not
independently booted historical applications. Each case has 61 paired samples
per arm after exactly one fixture-first warmup; the first is after fixture writes,
not a fresh-process cold measurement. `32` means tasks per fixture, not samples.
All raw samples are retained; none are filtered as outliers. Percentiles use
nearest-rank `ceil(n*p)`; paired-delta summaries in the report use the ordered
sample median and index `round((n-1)*p)` for p10/p90. The injected 1 ms is per
storage exchange. Tests compare the same response fields for all arms. Timers
and the Python isolation guard add observer overhead and host contention remains.

`isolation_guard/sitecustomize.py` is the actual scratch guard used for the
strict-project run. `checkout_project_benchmark.py` preserves the earlier
benchmark's exact guard; the earlier run set `TOFU_PROJECT_PATH` to the isolated
source checkout, while its data, home and temp directories were scratch. The
strict run sets that project path to scratch too; pytest subsequently scrubs the
variable and configures its own scratch authority. The guard's `PROJECT_ROOT`
is the measured host's canonical checkout root; inspect and adjust that one
value for another host before use, and record the changed SHA-256. It is a Python
pre-import guard, **not a kernel sandbox**: it refuses unguarded executables,
external application state and unregistered loopback destinations, but does not
prove native/C code cannot issue direct syscalls. Consequently these files do
not qualify a native TofuDB or production deployment. It deliberately suppresses
`.env` loading and directs pytest temporary placement to the supplied root.

A reproducible SQLite run from an isolated task checkout (choose a private,
caller-owned temporary parent) is:

```sh
C="$PWD"
S="$(mktemp -d "${TMPDIR:?choose a private scratch parent}/coord.XXXXXX")"
mkdir -p "$S/guard" "$S/home" "$S/tmp" "$S/config" "$S/cache" "$S/share" "$S/data/config" "$S/project"
cp tests/perf_project_owner/isolation_guard/sitecustomize.py "$S/guard/sitecustomize.py"
printf '{}\n' > "$S/data/config/server_config.json"
printf '{}\n' > "$S/data/config/features.json"
BASE="$(mktemp -d "$S/tmp/pytest.XXXXXX")"
env -i HOME="$S/home" TMPDIR="$S/tmp" XDG_CONFIG_HOME="$S/config" \
  XDG_CACHE_HOME="$S/cache" XDG_DATA_HOME="$S/share" \
  TOFU_DATA_DIR="$S/data" TOFU_PROJECT_PATH="$S/project" \
  ISOLATION_ROOT="$S" ISOLATION_CHECKOUT="$C" PYTHONPATH="$S/guard:$C" \
  PYTHONNOUSERSITE=1 PYTHONDONTWRITEBYTECODE=1 PYTEST_DISABLE_PLUGIN_AUTOLOAD=1 \
  GIT_CONFIG_NOSYSTEM=1 PATH='/usr/bin:/bin' "$C/.venv/bin/python3" -m pytest -s -q \
  -p no:cacheprovider --basetemp="$BASE" -k 'not native' \
  tests/storage/test_coordinator_progress_load_measurement.py
```

## Pinned red and witness boundaries

`pinned_28460f3e_red_probes.txt` is the exact synthetic two-test source used on
commit `28460f3e402ca5b8937a2c33bcaadac70f5a68fc` (SHA-256
`8371e54bd9c3e6e1d900e5059ad358b7555ef4a2ea0a4e7c7175c68f9c88f47c`).
With an isolated scratch checkout of that tree, copy the text to
`tests/storage/test_coordinator_rework_red.py` in that scratch tree and run the
same `env -i`/guard prelude above, setting `PYTHONPATH` to
`$S/guard:$S/baseline`, with:

```sh
cd "$S/baseline"
env -i HOME="$S/home" TMPDIR="$S/tmp" XDG_CONFIG_HOME="$S/config" \
  XDG_CACHE_HOME="$S/cache" XDG_DATA_HOME="$S/share" \
  TOFU_DATA_DIR="$S/data" TOFU_PROJECT_PATH="$S/baseline" \
  ISOLATION_ROOT="$S" ISOLATION_CHECKOUT="$C" \
  PYTHONPATH="$S/guard:$S/baseline" PYTHONNOUSERSITE=1 PYTHONDONTWRITEBYTECODE=1 \
  PYTEST_DISABLE_PLUGIN_AUTOLOAD=1 PATH='/usr/bin:/bin' \
  "$C/.venv/bin/python3" -m pytest -q -p no:cacheprovider \
  tests/storage/test_coordinator_rework_red.py
```

On the pinned tree both tests failed (pytest exit 1); the actual current
executable specifications are in `tests/storage/test_coordinator_progress_witness.py`.
The owner/project source-mismatch unit negatives also failed before the
source-scope fence and passed after it; the production route always constructs
its source witnesses from the same owner/project, so these artificial mixed-scope
unit fixtures alone do not establish an externally reachable leak. Copies still
pass explicit tenant checks, and final versioned storage checks remain mandatory.

Before trusting another host's run, exercise the guard's external synthetic
canary (`open` and `stat`, including `dir_fd`), child-process isolation and
unowned loopback refusal. Never point it at a real data directory, a deployed
storage credential, or an existing service. Independently test source-matched
native behavior in an appropriate process/network sandbox; a missing native
binary or unproved isolation remains unknown, not a pass.


## Verification command and limitations

Using the same scratch variables and `env -i` prelude, the post-merge adjacent
suite was run with the following arguments (the xdist plugin is explicit because
plugin autoload is disabled):

```sh
env -i HOME="$S/home" TMPDIR="$S/tmp" XDG_CONFIG_HOME="$S/config" \
  XDG_CACHE_HOME="$S/cache" XDG_DATA_HOME="$S/share" \
  TOFU_DATA_DIR="$S/data" TOFU_PROJECT_PATH="$S/project" \
  ISOLATION_ROOT="$S" ISOLATION_CHECKOUT="$C" PYTHONPATH="$S/guard:$C" \
  PYTHONNOUSERSITE=1 PYTHONDONTWRITEBYTECODE=1 PYTEST_DISABLE_PLUGIN_AUTOLOAD=1 \
  GIT_CONFIG_NOSYSTEM=1 PATH='/usr/bin:/bin' \
  "$C/.venv/bin/python3" -m pytest -q -n 4 -p xdist.plugin -p no:cacheprovider \
  --basetemp="$BASE" -k 'not native' \
  tests/project_mod/test_coordinator_progress.py \
  tests/project_mod/test_coordinator_progress_evidence.py \
  tests/project_mod/test_coordinator_progress_interface.py \
  tests/project_mod/test_coordinator_progress_outcomes.py \
  tests/project_mod/test_coordinator_progress_races.py \
  tests/project_mod/test_coordinator_progress_replacement.py \
  tests/project_mod/test_coordinator_task_history.py \
  tests/project_mod/test_coordinator_evidence_witness.py \
  tests/storage/test_coordinator_board_work_evidence.py \
  tests/storage/test_coordinator_progress_witness.py \
  tests/storage/test_coordinator_parallel_evidence_boundary.py \
  tests/storage/test_storage_query_many.py \
  tests/api/test_api_v1_project_coordination.py \
  tests/conversation/test_conversation_sync_lineage.py \
  tests/conversation/test_conversation_stream_ownership.py \
  tests/project_mod/test_lead_turn_facts.py \
  tests/project_mod/test_coordinator_session_control.py
```

The manifest `rework_test_manifest.json` records observed pytest exit codes,
summary counts and failing/errored synthetic test names, including unsuccessful
intermediate runs. The wider pre-final gate had four collection errors when the
Python guard refused `git ls-files` in the global hardware-policy test. Those
errors remain errors; a later owner-only green run does not establish that global
gate. PostgreSQL tests skip without local test binaries. Native rework tests skip
without a source-matched test engine and a demonstrated process/network sandbox.
The recorded native benchmark in the predecessor is not proof for this change.
Actual process crash/restart replay, deployed storage, frontend/network behavior,
production P50/P95, event/serialization counts and fresh-process cold readings
remain unverified; the first-fixture observation is not a cold process.
