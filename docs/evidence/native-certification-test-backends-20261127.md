# Native certification test backends — read-only audit (2026-11-27)

Status: **read-only investigation**. No production or test code, `tests/conftest.py`,
`gate.py`, `checkout_tasks.py`, live configuration, service, real engine or real
database was changed or started. This document records what is proven, what is
disproven, and what remains unknown.

Audited revision: **`1b76fba7` (pre-fix)**. During the audit `main` advanced and
was fast-forwarded several times. Current `main` **`4f3c3399`** contains
`71181d49 fix: pin certification pytest to its selected engine`, which adds
exactly the candidate pass-through this audit identified. The post-fix probe
and focused tests ran at `93179b9a`; later advances to `4f3c3399` did not change
any audited path. The reproduction in §4.1 is against `1b76fba7`; §4.1b re-runs
it on post-fix `main`. The landing verification skip-attribution change on the
way does not touch `_test_environment`.

## 0. Conclusion in one paragraph

At the audited revision `1b76fba7`, the authentication candidate's environment
was **not carried into the pytest child**. `checkout_tasks.lane()` set
`TOFU_TEST_TOFUDB_BIN` in its own process
(`scripts/engine_certification/checkout_tasks.py:59-62`), then built the child
environment with `landing_verification._test_environment()` (`:63-65`). That
function copies only a fixed allowlist
(`lib/project_mod/landing_verification.py:89-93,411-439`); the candidate variable
was not in it, while `TOFU_PERSONAL_STORAGE_BACKEND` was. The child therefore
received `TOFU_PERSONAL_STORAGE_BACKEND=tofudb` but **no**
`TOFU_TEST_TOFUDB_BIN`, `TOFUDB_BIN`, `TOFUDB_EXPECTED_SHA256` or
`TOFUDB_DIFFERENTIAL_BIN`. `tests/conftest.py:127-135` then deliberately makes
SQLite the process-wide default. In a real isolated pytest setup the automatic
fixtures actually selected SQLite and constructed
`lib.storage_authority_sql.adapters.sqlite.SQLiteBackend`; the explicit-native
negative control only reached a mocked embedded factory. The explicit native
cases that depend on the candidate (`semantic_authority[native]`,
`native_environment`, `context_driver[tofudb]`) therefore skipped, and one real
FF case was observed as `1 skipped` with pytest exit 0. The gate treats pytest
exit 0 as `ff-native` pass without counting skips
(`scripts/engine_certification/gate.py:330-340`), so a green gate label alone
does not prove those native cases ran.

Current `main` `4f3c3399` passes the candidate into the child after
sanitization (`checkout_tasks.py:65-69` in current main) and the new
`tests/deploy/test_engine_certification_checkout_tasks.py` covers that boundary;
the post-fix probe in §4.1b confirms the candidate is now present. The
**remaining** gap is gate acceptance: exit 0 still ignores skips, so a future
plumbing regression would be green again. Also unverified with a real engine is
how many of the native fixtures now actually run the candidate rather than a
deployment/build engine; the static prediction is described in §6.1.

This is **not** evidence of a production incident. No published certification
record, run log, or historical gate run was inspected. At `1b76fba7`, some FF
selections did start a native engine through a deployment resolver or a source
build even without the candidate; that was not the certified candidate and must
not be counted as candidate coverage. The exact number of native cases that
actually ran in any historical gate is therefore **unknown**.

## 1. Three layers that must not be conflated

The repository has three distinct things called “native”:

| Layer | What it proves | Source identity |
|---|---|---|
| Build (`checkout_tasks.build`, `gate.build`) | The checkout compiles an engine and the binary reports the checkout's source fingerprint. | Exact: `build_info.source_sha256 == source_fingerprint(checkout)` (`gate.py:251-260`). |
| Isolated certification (`gate.certify`, `certify-no-online-background`) | The exact candidate passes identity/library/probes with and without online background work. | Exact: `--prepare-only --candidate <candidate>`. |
| `ff-native` pytest subset (`gate.ff_native`) | “The candidate passed the native pytest subset.” | **At `1b76fba7` not established by the child environment**: the candidate was dropped before pytest; pytest exit 0 is accepted without skip accounting. Current `main` passes the candidate, but still accepts exit 0 with skips. |

Storage authority selection itself is described in `docs/STORAGE.md:31-36`;
the engine certification contract is `docs/NATIVE_STORAGE_LIFECYCLE.md:843-920`.
Neither document says a pytest child inherits a launcher's candidate artifact.
The gap is at the boundary between the certification process and the generic
landing-verification test environment.

## 2. Exact static findings

### 2.1 Pre-fix: the candidate is constructed, then dropped

At the audited revision `1b76fba7`, `scripts/engine_certification/checkout_tasks.py:58-71`:

```python
def lane(checkout, engine, junit, workers, pytest_args):
    for name in ('TOFU_TEST_TOFUDB_BIN', 'TOFU_PERSONAL_STORAGE_BACKEND'):
        os.environ.pop(name, None)
    os.environ['TOFU_PERSONAL_STORAGE_BACKEND'] = 'tofudb'
    os.environ['TOFU_TEST_TOFUDB_BIN'] = engine
    landing = _import_from(checkout, 'lib.project_mod.landing_verification')
    environment = landing._test_environment()
    environment['PYTHONPATH'] = str(checkout)
    ...
    return subprocess.call([*argv, *pytest_args], cwd=str(checkout), env=environment,
                           start_new_session=True)
```

The candidate is in the lane process's `os.environ`, but `environment` is a new
mapping. `_test_environment()` does not copy arbitrary variables.

Post-fix `main` (`93179b9a`; still present in `4f3c3399`) adds the post-sanitization pass-through:

```python
environment = landing._test_environment()
# This argument is the gate's candidate, not an inherited launcher value.
# Add it only after sanitization so pytest can source-match and pin it.
if engine:
    environment['TOFU_TEST_TOFUDB_BIN'] = engine
environment['PYTHONPATH'] = str(checkout)
```

This is the same one-line shape proposed in §6.1 and is covered by
`tests/deploy/test_engine_certification_checkout_tasks.py` (7 focused cases,
run green in this audit; no engine executed).

`lib/project_mod/landing_verification.py:89-93`:

```python
_INHERITED = ('HOME', 'USER', 'LOGNAME', 'HOSTNAME', 'CARGO_HOME', 'RUSTUP_HOME',
              'TOFU_STORAGE_TEST_POSTGRES', 'TOFU_STORAGE_TEST_POSTGRES_DSN_FILE',
              'TOFU_PERSONAL_STORAGE_BACKEND', 'TOFU_CHECKPOINT_SQL_TEST_LIBRARY',
              'TOFU_CHECKPOINT_SQL_TEST_SHA256', 'TOFU_NATIVE_TERMINAL_TEST_ARCHIVE',
              'TOFU_BLACKBOX_URL', 'TOFU_BLACKBOX_REFERENCE_URL')
```

and `:411-439` builds the child mapping from `_INHERITED` plus
`LANDING_`/`EXERCISE_`/`TOFU_TEST_SCENARIO_` prefixes. `TOFU_TEST_TOFUDB_BIN` is
conspicuously absent. This omission is intentional for landing records: the
test at `tests/project_mod/test_landing_verification.py:494-499` asserts that a
launcher's `TOFU_TEST_TOFUDB_BIN` must not partition recorded evidence. Reusing
that environment for the gate's native lane is the architectural mismatch.

### 2.2 The automatic test fixture resets the default to SQLite

`tests/conftest.py:127-135`:

```python
# The suite exercises the SQL authority unless a test deliberately selects
# native. ...
os.environ.pop('TOFU_PERSONAL_STORAGE_BACKEND', None)
os.environ['TOFU_PERSONAL_STORAGE_BACKEND'] = 'sqlite'
```

This runs at module import, before the session fixture and before any test. It
is the harness's explicit default, not a product default. It does **not** by
itself force a test that constructs `StorageSupervisor(backend='tofudb')` or
`TofuDbEngine` to use SQLite. The decisive loss for candidate-dependent tests
is the missing candidate variable, not this reset. The reset matters for tests
that rely on the process-wide backend without an explicit native fixture.

### 2.3 Explicit candidate verification existed but was not reached at `1b76fba7`

`tests/conftest.py:497-520`:

```python
def _configure_explicit_test_engine(environment) -> None:
    raw = environment.get('TOFU_TEST_TOFUDB_BIN')
    if not raw:
        return
    ...
    native_engine.verify_current(candidate, Path(__file__).resolve().parents[1])
    ...
    environment['TOFUDB_BIN'] = str(candidate)
    environment['TOFUDB_EXPECTED_SHA256'] = hashlib.sha256(candidate.read_bytes()).hexdigest()
    if not environment.get('TOFUDB_DIFFERENTIAL_BIN', '').strip():
        environment['TOFUDB_DIFFERENTIAL_BIN'] = str(candidate)
```

`verify_current` is the exact source admission
(`serverctl_pkg/native_engine.py:801-804`). If the candidate reached the child,
this function would pin its exact bytes and expose it to every fixture through
`TOFUDB_BIN` and `TOFUDB_DIFFERENTIAL_BIN`. At `1b76fba7`, because the candidate
was dropped, this whole path was skipped. No source-match check was weakened;
it was simply not invoked for the gate's pytest child. Current `main` supplies
the candidate, so `verify_current` now runs; the focused test in
`tests/deploy/test_engine_certification_checkout_tasks.py` covers both the
matching and non-matching identities.

A synthetic plumbing check (candidate supplied explicitly, `verify_current` and
the staleness advisory safely mocked) confirmed the intended propagation:

```json
{
  "backend": "sqlite",
  "test_bin": "/tmp/.../candidate",
  "bin": "/tmp/.../candidate",
  "expected_sha": "5c69...8176",
  "differential_bin": "/tmp/.../candidate",
  "deployment_resolution": "/tmp/.../candidate"
}
```

This is a plumbing observation only; it did not validate a real engine. It
shows that a one-line candidate pass-through would make
`_configure_explicit_test_engine` set the exact artifact pins, and that
`resolve_deployment_binary()` would then prefer the same artifact because it
merges `.env` under the process environment and `TOFUDB_BIN` wins
(`scripts/check_tofudb_engine_drift.py:96-112`).

### 2.4 Explicit native fixtures and their skip paths

- `tests/support/semantic_authorities.py:57-84` (native branch) reads
  `TOFUDB_BIN`; if empty it calls
  `pytest.skip("Set TOFUDB_BIN to a source-matched native engine")`
  (`:65-67`). With the candidate dropped, this is the path for every
  `semantic_authority[native]` case.
- `tests/server/test_native_storage_service.py:197-202` (`native_environment`)
  reads `TOFU_TEST_TOFUDB_BIN`; if empty it calls
  `pytest.skip('requires an explicitly source-certified TOFU_TEST_TOFUDB_BIN')`.
- `tests/model_routing/test_model_context_read.py:14-23` uses
  `context_driver[tofudb]` → `tofudb_daemon` → `tofudb_binary` →
  `ensure_engine_binary` (`tests/support/tofudb_binary.py:162-196`). That
  resolver honors `TOFUDB_DIFFERENTIAL_BIN` first; with the candidate dropped it
  may cargo-build the checkout, use a stable/debug binary, or skip. It is not
  the gate candidate.
- `tests/turn_lifecycle/test_task_event_delivery.py:18-28` (`storage[tofudb]`)
  calls `resolve_deployment_binary()` and starts a real
  `StorageSupervisor(backend='tofudb')`. This can launch a deployment engine,
  not the candidate; `StorageSupervisor` uses `verify_admissible` (the keep
  rule), not exact candidate identity. The same fixture family is imported by
  many `tests/turn_lifecycle` files.
- `tests/storage/test_storage_application_contract.py:26-52`
  (`application_storage[tofudb|tofudb_embedded]`) also calls
  `resolve_deployment_binary()` and selects the native backend explicitly.

These paths are the reason a simplistic “the gate ran zero native tests” claim
is also unproven: some of them may run a real native engine, just not the
certified candidate.

### 2.5 Gate acceptance does not count skips

`scripts/engine_certification/gate.py:330-340`:

```python
def ff_native(self, engine: Path) -> bool:
    ...
    rc, log = self._run('ff-native', argv)
    summary = {'missing_in_checkout': missing, 'first_rc': rc}
    if rc == 0:
        return self._record('ff-native', started, at, True, argv=argv, rc=rc, log=log, **summary).verdict == 'pass'
```

`failed_test_files()` (`gate.py:182-188`) collects only `failure`/`error` XML
nodes, not `skipped`. Thus an all-skipped native selection with exit code 0 is
recorded as a pass. The subsequent serial rerun is only for failed files; it
does not exist for skips.

## 3. Test inventory

### 3.1 Selection shape

`FF_NATIVE_TESTS` (`gate.py:53-72`) contains **40 paths**: 7 directories and 33
files, all present at the audited revision. The pytest selection adds
`-k 'tofudb or native'` (`gate.py:73`), so the effective units are collected
items, not the 40 path entries. `-k` matches node IDs (test names, class names,
parameter IDs and markers), **not fixture names**; a filename containing
`native` also matches. This is why the subset contains many model-protocol
tests that never construct a storage engine.

A clean, guarded `--collect-only` over nine representative files (no test
bodies run) selected **143 items** and exited 0:

| File | Selected |
|---|---:|
| `tests/server/test_native_storage_service.py` | 14 |
| `tests/storage/test_native_storage_connection.py` | 29 |
| `tests/turn_lifecycle/test_native_file_recovery.py` | 22 |
| `tests/turn_lifecycle/test_task_event_delivery.py` | 9 |
| `tests/turn_lifecycle/test_initiator_survives_reload.py` | 12 |
| `tests/storage/test_project_dispatch_repository_segments.py` | 22 |
| `tests/storage/test_project_dispatch_wake_contention.py` | 5 |
| `tests/storage/test_project_dispatch_segments.py` | 14 |
| `tests/model_routing/test_model_context_read.py` | 16 |

A guarded attempt over all 40 paths reported **762 items in 77 files**, but the
process exited 2: the audit guard denied collection-time subprocesses and left
3 collection errors. The 762 is therefore an observed partial count, not a
definitive full-suite count. It is used below only for family proportions.

### 3.2 Family classification of the 762 observed items

| Family | Observed items | Actual construction path | Candidate? |
|---|---:|---|---|
| `semantic_authority[native]` | 344 | `tests/support/semantic_authorities.py` native branch; requires `TOFUDB_BIN`; skips when absent. | At `1b76fba7` skipped. Current main passes the candidate; conftest sets `TOFUDB_BIN`. Static prediction: uses candidate. |
| `storage[tofudb]` family | 156 | `tests/turn_lifecycle/test_task_event_delivery.py:18-28`, `tests/research/test_research_workspace_evidence_guard.py:12-23`, and imports; real `StorageSupervisor(backend='tofudb')`, often via `resolve_deployment_binary()`. | At `1b76fba7` deployment/build engine, not candidate. Current main sets `TOFUDB_BIN` before the fixture resolves, so the resolver should prefer the candidate; not run with a real engine. |
| `context_driver[tofudb]` | 13 | `tests/model_routing/test_model_context_read.py` → `ensure_engine_binary`; differential bin if set, else build/stable/debug. | At `1b76fba7` no candidate. Current main sets `TOFUDB_DIFFERENTIAL_BIN`; static prediction: candidate. |
| `native_environment` | 9 | `tests/server/test_native_storage_service.py:197-202`; requires `TOFU_TEST_TOFUDB_BIN`. | At `1b76fba7` skipped. Current main passes the candidate. |
| `storage[sqlite]` (selected because the test name contains `native`) | 11 | `tests/turn_lifecycle/test_native_file_recovery.py`; explicit `storage[sqlite]`. | No, deliberately SQLite. |
| Other | 229 | Name-only matches (`native_route`, `native_metadata`, `native_compaction`, fastpath planning, v2 client fakes, connection-document fakes, host-plan `SimpleNamespace`, landing-verification unit tests, etc.), plus `application_storage[tofudb*]` cases. | Mixed. Many are fake/unit; a few are other real authority fixtures. Not individually proven here. |

The 229 residual is deliberately not overstated. Examples with exact evidence:

- **Fake transport, native name only**:
  `tests/storage/test_native_storage_connection.py:63-112` uses
  `engine.write_bytes(b'admitted-engine')` and a fake `StorageV2Client`;
  no engine is executed. `tests/storage/test_storage_v2_client.py` substitutes
  `_FakeSession`. `tests/storage/test_native_fastpath_auto.py` mocks placement,
  fsync and statvfs. `tests/server/test_native_storage_host_plan.py` passes a
  `SimpleNamespace` supervisor. `tests/server/test_native_storage_service.py`'s
  five non-`native_environment` cases use fake records/runtimes.
- **Model-protocol “native”, no storage engine**:
  `tests/model_routing/test_native_route.py`, `test_native_issued_route.py`,
  `test_model_routing_contract.py:547`, `tests/llm_dispatch/test_native_compaction_policy.py`,
  `tests/router/test_router_silence.py:600-708`.
- **Native data fixtures without an engine**:
  `tests/turn_lifecycle/test_turn_metadata_validation.py:89-111` uses a JSON
  `native_metadata` fixture; `test_turn_native_settings_hydrate.py` runs a Node
  harness; `test_turn_cost_projection.py:145` is a pure cost projection.
- **Other real authority fixture**:
  `tests/turn_lifecycle/test_dispatch_authority_settlement.py` imports
  `application_storage` (`tests/storage/test_storage_application_contract.py:26-52`),
  which selects `tofudb`/`tofudb_embedded` and resolves a deployment binary.
  This is native, but not the candidate.

## 4. Isolated experiment: what actually happened

The experiment ran in a fresh `mktemp` directory with isolated `HOME` and
`TMPDIR`, `PYTHONPATH` pointing at this worktree, the project `.venv/bin/python3`,
bytecode disabled, pytest cache disabled, and a Python audit hook that denies
subprocesses, sockets, SQLite connects and writes outside the scratch directory.
`tests/conftest.py` was the real file (SHA-256
`befab0a8...94c41`); `lib/conversation_sync/repository.py` was the real file
(SHA-256 `a7badbd0...c6af`); `SQLiteBackend` came from the worktree's
`lib/storage_authority_sql/adapters/sqlite.py` (SHA-256 `d08b57f8...67e9`).

### 4.1 Candidate-loss probe at `1b76fba7` (no child started)

A non-executable fake candidate was supplied to the real
`scripts/engine_certification/checkout_tasks.py::lane`, with
`subprocess.call` intercepted. The would-be child environment was:

```json
{
  "backend": "tofudb",
  "test_bin": null,
  "bin": null,
  "expected_sha": null,
  "candidate_executable": false,
  "candidate_sha256": "78c07d399a70427f9b56ee2a200f032a178e54aa0fcd28ddc41298dba9bcb8e2",
  "argv": ["<worktree>/.venv/bin/python3", "-m", "pytest", "-p", "no:cacheprovider",
           "-rfEs", "--continue-on-collection-errors", "--junitxml=/tmp/.../unused.xml",
           "test_synthetic.py"],
  "cwd": "<worktree>"
}
```

At `1b76fba7`, the candidate SHA-256 never appeared in the child environment.
This is the direct reproduction of the reported loss. No child, engine or
database ran.

### 4.1b Post-fix probe on current `main`

After fast-forwarding to `93179b9a`, the same probe (a new non-executable fake
candidate, `subprocess.call` still intercepted) observed:

```json
{
  "lane_rc": 0,
  "candidate_sha256": "9fd81ed7aea5ff3338163008ed2e2250fd5d8eb83971da10feba746ae5dfe369",
  "child_started": false,
  "env": {
    "backend": "tofudb",
    "test_bin": "/tmp/.../candidate",
    "bin": null,
    "expected": null,
    "differential": null
  }
}
```

`TOFUDB_BIN` and the pins are still null at the lane boundary; they are set by
`tests/conftest.py` only after its `verify_current` call. The candidate itself
is now present. The new focused test file
`tests/deploy/test_engine_certification_checkout_tasks.py` passed 7/7 in this
worktree; it intercepts the identity probe and never executes an engine.

### 4.2 Real conftest + automatic fixture setup at `1b76fba7`

A synthetic pytest test was run with the real `tests/conftest.py` registered as
a plugin and a `--confcutdir` outside the repository so pytest could not register
the same conftest twice. The test body only inspected the environment and
constructed production classes. Observed events:

```text
PROBE {"event": "process_before_conftest", "backend_env": "tofudb", "test_engine": null}
PROBE {"event": "after_real_conftest_import", "backend_env": "sqlite"}
PROBE {"event": "fixture", "backend_env": "sqlite",
       "data_dir": "/tmp/.../tmp/tofu-pytest-runs-1000/tofu-test-data-pid-...",
       "storage_project_root": "/tmp/.../tofu-test-storage-pid-..."}
PROBE {"event": "repository", "type": "lib.conversation_sync.repository.SidecarConversationSyncRepository",
       "snapshot_result": "not started: database_unavailable"}
PROBE {"event": "runtime_selection", "selection": "sqlite", "source": "explicit",
       "supervisor": "lib.storage.supervisor.StorageSupervisor", "ready": false}
PROBE {"event": "sqlite_launch_intercepted",
       "command": ["<worktree>/.venv/bin/python3", "-m", "lib.storage_authority_sql"],
       "backend_env": "sqlite", "executed": false}
PROBE {"event": "actual_unstarted_backend",
       "type": "lib.storage_authority_sql.adapters.sqlite.SQLiteBackend",
       "config_backend": "sqlite", "db_exists": false,
       "anchor_connection": null, "started": false}
```

The real session fixture also loaded `_configure_test_env`,
`_restore_nc_patched_sources` and `production_api_guard`; `lib.__file__` and
`tests/conftest.py` both resolved inside this worktree. `1 passed`. The SQL
child process was intercepted before `Popen`; no SQL process, no SQLite file and
no database connection was created. The `SQLiteBackend` object was constructed
but never started (`_anchor_connection is None`, `db_exists false`).

### 4.3 Explicit native negative control

After the fixtures, the same process set `TOFU_PERSONAL_STORAGE_BACKEND=tofudb`
and `TOFUDB_TRANSPORT=embedded` and constructed a real `StorageSupervisor`. The
supervisor selected `tofudb` (`source=explicit`) and called a mocked
`_start_embedded`, returning a `FakeNativeClient`. No candidate existed; no
engine was admitted or executed; `verify_current` was neither called nor mocked:

```text
PROBE {"event": "native_negative_control", "selected": "tofudb",
       "source": "explicit", "transport": "embedded",
       "real_engine_created": false,
       "source_match": "not invoked, not mocked"}
```

This proves the supervisor can select native when a test explicitly says so; it
does **not** prove native readiness, candidate identity or source match.

### 4.4 Real FF case at `1b76fba7`: skip is green

The actual FF case
`tests/server/test_native_storage_service.py::test_native_stays_warm_across_clients_and_rotates_after_crash`
was run with the real conftest and a test-body guard that would fail if the
body were entered. Without `TOFU_TEST_TOFUDB_BIN`:

```text
SKIPPED [1] tests/server/test_native_storage_service.py:231:
  requires an explicitly source-certified TOFU_TEST_TOFUDB_BIN
1 skipped, 1 warning in 0.21s
```

pytest exit code was **0**. This is the exact shape the gate accepts as
`ff-native pass` (`gate.py:339-340`) without inspecting the skip.

## 5. What is proven, disproven, and still unknown

### Proven

1. At `1b76fba7`, `checkout_tasks.lane()` did not put the candidate into the
   pytest child environment (`checkout_tasks.py:63-65`;
   `landing_verification.py:89-93,429-439`). Post-fix `main` (`93179b9a`, unchanged in `4f3c3399`) does.
2. At `1b76fba7`, the child process inherited
   `TOFU_PERSONAL_STORAGE_BACKEND=tofudb`, then the real
   `tests/conftest.py:134-135` set it to `sqlite` at import.
3. At `1b76fba7`, the real automatic fixture selected SQLite; the actual
   repository, runtime and supervisory selection were SQLite; the SQL child
   launch was observed at the `Popen` boundary but not executed. The backend
   reset remains current behavior for tests that do not explicitly select
   native.
4. `semantic_authority[native]` and `native_environment` depend on
   `TOFUDB_BIN`/`TOFU_TEST_TOFUDB_BIN`; at `1b76fba7`, with the candidate
   dropped, they skipped. Current `main` supplies the candidate, so the static
   path now reaches `verify_current` and the native fixture.
5. At `1b76fba7`, the real `native_environment` case skipped with pytest exit 0.
6. `ff-native` records pass on exit 0 without counting skips (still current).
7. Build and isolated `certify` layers do use exact source identity; the
   source-match assertion itself is not weakened.
8. Current `main`'s focused test
   `tests/deploy/test_engine_certification_checkout_tasks.py` covers candidate
   pass-through, source-match acceptance/rejection and no-default fallback; it
   passed 7/7 here without executing an engine.

### Disproven or not supported

- “The gate's `TOFU_PERSONAL_STORAGE_BACKEND=tofudb` means the storage backend
  under test was native.” False as stated: at `1b76fba7` the child got the
  variable, but the automatic fixture reset it to SQLite, and the observed
  actual backend was SQLite. The variable alone is never proof of the backend.
- “A green `ff-native` check proves every selected native case ran.” Not
  supported: exit 0 is still accepted without skip accounting, and an actual
  native case was observed skipped with exit 0 at `1b76fba7`.
- “The current production certification is wrong, or an incident already
  happened.” Not established. No record, run log, or deployed artifact was
  inspected; no production process or database was touched.
- “Current main still drops the candidate.” Disproven by `71181d49` and the
  post-fix probe in §4.1b.

### Unknown

- The exact number of native cases that ran in any historical `ff-native` run.
  The 762-item count is a partial guarded collection; the full count is not
  claimed.
- Whether a particular published certification record was produced with the
  candidate absent or with a deployment/build engine. Would require reading
  `packages/tofu-db/target/engine-certifications/...` and the run’s JUnit/log,
  which this audit did not do.
- The 229 residual items’ individual backend. Some are confirmed fakes; a few
  are other real authority fixtures; the rest are name-only or not individually
  traced.
- Whether every path under the 7 FF directories is collectable without side
  effects. The guarded collection exited 2 due to denied subprocesses.
- How many native cases actually run the candidate on current `main` when a
  real source-matched engine is available. The post-fix probe verifies the
  candidate reaches the child, but no real engine was built or executed here.

## 6. Minimal fix design; concurrent main fix

### 6.1 One-line plumbing fix, preserving landing-record isolation

**Status:** current `main` `4f3c3399` already implements this in `71181d49`
(with a guard `if engine:`); this audit did not apply it. The shape is:

In `scripts/engine_certification/checkout_tasks.py::lane`, after
`_test_environment()`:

```python
environment = landing._test_environment()
if engine:
    environment['TOFU_TEST_TOFUDB_BIN'] = engine
environment['PYTHONPATH'] = str(checkout)
```

Do **not** add `TOFU_TEST_TOFUDB_BIN` to `landing_verification._INHERITED`:
that would make a launcher-specific path an evidence-key input and reintroduce
the record partitioning that `tests/project_mod/test_landing_verification.py:494-499`
prevents. Set it only in the gate's lane child.

Why this is sufficient for the candidate-dependent families:

- `tests/conftest.py:497-520` sees the variable, calls exact
  `native_engine.verify_current`, and sets `TOFUDB_BIN`,
  `TOFUDB_EXPECTED_SHA256` and `TOFUDB_DIFFERENTIAL_BIN`.
- `semantic_authority[native]` then reads `TOFUDB_BIN` and runs the candidate.
- `native_environment` reads `TOFU_TEST_TOFUDB_BIN` and runs the candidate.
- `context_driver[tofudb]` gets `TOFUDB_DIFFERENTIAL_BIN`, which
  `ensure_engine_binary` honors first.
- `storage[tofudb]` and `application_storage[tofudb]` call
  `resolve_deployment_binary()`, which merges `.env` under the process
  environment; `TOFUDB_BIN` from conftest wins, so they resolve the candidate
  rather than a deployed engine.

The post-fix probe in §4.1b confirms the candidate now reaches the child. The
rest of this propagation is a static prediction; it was **not** run with a real
source-matched candidate because that would require a real engine build. The
plumbing was verified with a fake candidate and safe mocks, and current main's
focused test passed 7/7.

### 6.2 Guard against silent skip regressions

Current main has the one-line fix, but the gate can still regress if a fixture
skips for another reason. Minimal gate-side change:

- In `ff_native`, when `rc == 0`, parse `ff-native.xml` and record
  `skipped` counts in `summary`; fail when a declared candidate-dependent case
  is skipped. At minimum, require zero skips among the explicit candidate
  families (`semantic_authority[native]`, `native_environment`,
  `context_driver[tofudb]`), not among name-only `native` matches.
- Alternatively add one bounded gate probe case that reads
  `TOFUDB_BIN`/`TOFU_TEST_TOFUDB_BIN`, asks the binary for its build identity
  and asserts the source SHA-256 equals the gate's `source_sha256`. That case
  would fail loudly if the candidate is dropped again, without relying on the
  broad `-k` selection.

Do not make “skip” a generic pass; also do not fail legitimate platform skips
in name-only native tests. The declared required set belongs in the gate’s
evidence contract.

### 6.3 What not to do

- Do not remove `native_engine.verify_current` or accept an unpinned candidate.
- Do not set `TOFUDB_BIN` to an arbitrary path in `tests/conftest.py`; the
  existing explicit-candidate verification is the correct admission boundary.
- Do not add arbitrary environment variables to `_INHERITED`; only the gate lane
  needs the candidate, and landing evidence must remain launcher-independent.
- Do not infer the backend from `TOFU_PERSONAL_STORAGE_BACKEND`; the probe shows
  the variable can be present while the actual selected backend is SQLite.

## 7. Reproduction

All commands are read-only with respect to the repository. Use a fresh scratch
root; never point `HOME`/`TMPDIR` at the live deployment.

### 7.1 Candidate pass-through probe

Run this on `1b76fba7` to reproduce the loss, or on current `main` to verify the
fix. The candidate is deliberately non-executable and the child is intercepted;
no engine starts.

```sh
R=$PWD
D=$(mktemp -d "${TMPDIR:-/tmp}/tofu-native-lane.XXXXXXXX")
mkdir -p "$D/home"
printf 'synthetic candidate\n' > "$D/candidate"   # deliberately non-executable
env -i HOME="$D/home" PYTHONPATH="$R" PYTHONDONTWRITEBYTECODE=1 \
  PATH=/usr/bin:/bin PROBE_REPO="$R" PROBE_TMP="$D" \
  "$R/.venv/bin/python3" -B - <<'PY'
import json, os
from pathlib import Path
from unittest.mock import patch
from scripts.engine_certification import checkout_tasks
root = Path(os.environ['PROBE_REPO']).resolve()
tmp = Path(os.environ['PROBE_TMP']).resolve()
seen = {}
def capture(argv, **kw):
    env = kw['env']
    seen.update(backend=env.get('TOFU_PERSONAL_STORAGE_BACKEND'),
                test_bin=env.get('TOFU_TEST_TOFUDB_BIN'),
                bin=env.get('TOFUDB_BIN'),
                expected=env.get('TOFUDB_EXPECTED_SHA256'))
    return 0
with patch.object(checkout_tasks.subprocess, 'call', capture):
    checkout_tasks.lane(root, str(tmp / 'candidate'), str(tmp / 'x.xml'), '0', ['x.py'])
print(json.dumps(seen, indent=2))
# 1b76fba7: test_bin is None. Current main: test_bin is the candidate path.
assert seen['backend'] == 'tofudb'
assert seen['test_bin'] in (None, str(tmp / 'candidate'))
PY
```

Expected at `1b76fba7`: `backend=tofudb`, all three candidate fields `None`.
Expected on current `main`: `backend=tofudb`, `test_bin` = candidate path;
`bin`/`expected` remain `None` until conftest verifies the candidate.

### 7.2 Real conftest reset + actual SQLite selection

```sh
R=$PWD
D=$(mktemp -d "${TMPDIR:-/tmp}/tofu-native-fixture.XXXXXXXX")
mkdir -p "$D/home" "$D/tmp"
cat > "$D/test_probe.py" <<'PY'
import os
def test_probe():
    import lib, tests.conftest as c
    from lib.conversation_sync.repository import SidecarConversationSyncRepository
    from lib.storage.service import storage_runtime
    from lib.storage.supervisor import StorageSupervisor
    assert os.environ['TOFU_PERSONAL_STORAGE_BACKEND'] == 'sqlite'
    repo = SidecarConversationSyncRepository()
    runtime = storage_runtime()
    supervisor = runtime._supervisor
    assert isinstance(supervisor, StorageSupervisor)
    assert supervisor._deployment_selection().storage_backend == 'sqlite'
    print('backend=', os.environ['TOFU_PERSONAL_STORAGE_BACKEND'], 'runtime=', type(runtime), 'supervisor=', type(supervisor))
PY
printf '[pytest]\n' > "$D/pytest.ini"
env -i HOME="$D/home" TMPDIR="$D/tmp" PYTHONPATH="$R" PYTHONDONTWRITEBYTECODE=1 \
  PYTEST_DISABLE_PLUGIN_AUTOLOAD=1 TOFU_PERSONAL_STORAGE_BACKEND=tofudb \
  PATH=/usr/bin:/bin "$R/.venv/bin/python3" -B - "$D" <<'PY'
import os, sys
from pathlib import Path
from serverctl_pkg import local_placement
local_placement.pin_temporary_directory = lambda *a, **k: None
import pytest, tests.conftest as real
D = Path(sys.argv[1])
raise SystemExit(pytest.main([
    '-q', '-s', '-p', 'no:cacheprovider', '-c', str(D/'pytest.ini'),
    '--confcutdir', str(D), '--basetemp', str(D/'pytest-tmp'),
    str(D/'test_probe.py')], plugins=[real]))
PY
```

Without a candidate, the test proves the automatic fixture's process-wide
default is SQLite even though the launcher exported `tofudb`. With a real
source-matched candidate, current main's conftest would additionally set
`TOFUDB_BIN` and the pins; this script deliberately omits one. It does not
start a SQL child or create a database.

### 7.3 Real FF case skip

Use the same scaffold with a `BlockRealBody` plugin and target:

```sh
"$R/.venv/bin/python3" -B - "$R" "$D" <<'PY'
# register tests.conftest as plugin; --confcutdir "$R/tests/server";
# target tests/server/test_native_storage_service.py::test_native_stays_warm_across_clients_and_rotates_after_crash
# a pytest_runtest_call hook raises if the body is entered.
PY
```

Without `TOFU_TEST_TOFUDB_BIN`, expected:
`SKIPPED ... requires an explicitly source-certified TOFU_TEST_TOFUDB_BIN`,
pytest exit 0.

### 7.4 Guarded collection (no test bodies)

A `--collect-only` run with `-k 'tofudb or native'` over the nine representative
files produced 143 items and exit 0. Over all 40 paths it reported 762 items but
exit 2 because the audit guard denied collection-time subprocesses; treat that
as partial. Any reviewer repeating this should keep the same audit guard and use
a disposable `HOME`/`TMPDIR`.

## 8. Limitations of this audit

- The audit hook is a Python-level guard, not an OS sandbox. It denied observed
  `socket.bind` (urllib3 IPv6 probe), `subprocess.Popen` (`git rev-parse` in
  conftest's source-poison warning), `os.kill` and some writes outside scratch.
  The conftest Git-source warning therefore did not complete; that is a
  limitation, not a source-match result.
- `pin_temporary_directory` was mocked in the experiment so `TMPDIR` stayed in
  the scratch root. In a real gate the function may deliberately redirect to the
  host scratch disk.
- No real native engine, real database, service, live configuration or
  certification record was read or written. No conclusion is drawn about any
  historical production certification.
- The 762-item collection is partial (exit 2); family counts are proportions,
  not a definitive case count.
- The candidate pass-through is confirmed by the post-fix probe and current
  main's focused tests, but the downstream native-fixture coverage was not
  validated against a real source-matched candidate/engine.

## 9. Acceptance checklist mapping

1. **Reviewed FF_NATIVE_TESTS, conftest and source-match path; declared each
   test's actual declared/instantiated backend and environment scope.**
   Done for the 40 paths at the family level and for representative exact
   fixtures. The 229 residual is explicitly marked mixed/unproven, with
   confirmed fake and other-real-authority examples. See §2, §3.
2. **Independent fake/temp check of at least one reset path and one explicit
   native negative control; unknown where no native engine is available.**
   Done: real conftest reset, real automatic fixture, repository/runtime/
   supervisor selection, intercepted SQL child, unstarted SQLiteBackend; native
   negative control reached the mocked embedded branch only; the real FF case
   skipped with exit 0. No production engine/database/service touched. See §4.
3. **Report proven/unproven with lines, commands, counts, minimal fix or
   falsification; commit read-only evidence checkpoint.**
   Done in this file. The candidate pass-through is now in current `main`
   (`71181d49`); the remaining gate-side skip/identity assertion is proposed but
   not applied. No code was changed by this audit.
