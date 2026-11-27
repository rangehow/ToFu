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

Before trusting another host's run, exercise the guard's external synthetic
canary (`open` and `stat`, including `dir_fd`), child-process isolation and
unowned loopback refusal. Never point it at a real data directory, a deployed
storage credential, or an existing service. Independently test source-matched
native behavior in an appropriate process/network sandbox; a missing native
binary or unproved isolation remains unknown, not a pass.
