# Project Coordinator: independent synthetic assessment

**Outcome:** retained frontend stdout reports 24 component tests and two
checks in the author-described pre-cancel diagnostic passed, but the exact
app/test source identity for those runs
is **unknown**. A guarded Quart → SQLite Sidecar run retains 80 ordered
samples. There is no real-browser → real-API → database measurement, and
neither the user's persistent loading nor production latency has been
established. This is an assessment only: no production code or tuning parameter
was changed.

## Revisions, preservation and evidence limits

- The backend measurement's recorded **application HEAD**: `9f88ca2167fcd5dec94e27e1cb4f320a449102f9`
  (tree `28c53a9b1597867f9d7cd08cee373c8ab89e0ab9`). The empty Git diff and
  status at capture covered only tracked files under `lib`, `routes`,
  `contracts`, `server.py`, `runtime_guards.py`, and `bootstrap_pkg`; status
  excluded untracked files. The fixture required matching start/end snapshots,
  not a clean state; a stable dirty state could pass. These fields do **not**
  establish that the whole checkout or all first-party imports were clean.
  The **harness** was uncommitted and is identified independently by version
  `backend-interleaved-assignment-v1` and individual SHA-256s in
  [`backend_current.json`](backend_current.json). In particular the measured
  benchmark file hash is `980e3091a63bd6a20fd65b1263ef75a6606f20242ac724882411affe75d2f835`
  and pre-import guard hash is
  `ccf316ef6ed907a617fabeb0cd3ab0a34e56c983479c42e8887c18e57a84ce79`.
  After capture, one Ruff-only comment was added to the self-test: measured
  SHA `bc917cde3fcfcd7acf6f09821a9ad596952c621ca58724d6ad81f6792e886335`,
  current SHA `f16a892c708c77438109fb99bb403ffca896d28817e80d5a9b4c92dd8ed9ea43`.
  The exact measured self-test bytes are retained under
  [`evidence/backend-current/`](evidence/backend-current/); the verifier
  explicitly reports this mismatch rather than silently treating them equal.
  The selected hashes and recorded `lib`/`server` paths do not attest to all
  first-party imports, native libraries, previously executed bytes, or the
  Sidecar child. Details, including follow-up HEAD drift, are in the separate
  [`backend_current.annotation.md`](backend_current.annotation.md).
  The previous delivery `a4bd79286e270441d4166d20450e4dbcaf377d1f` is a merge
  with tree `d1c3b1c281c9590ba0a758a0faa956094804aeca`, not the measured
  tree `28c53a9b1597867f9d7cd08cee373c8ab89e0ab9`. Their tracked source
  differences include five `packages/tofu-search/tofu_search/fetch` files.
  No runtime measurement of the `a4bd` delivery tree is established; a later
  Git-tree comparison cannot prove the original run's loaded bytes.
- [`backend_before.json`](backend_before.json) is the unchanged old 360-record
  sample, SHA-256 `f675945e4d0bab0e9e4fad6860c0842df0e1398683bc3c70c901955e6e47458f`.
  Its *reported* application HEAD was `840f739ac4602d9c16114d1f5c94d24413b755d0`;
  the old harness was committed later at `86830ffa2bb6de68fea55a0c146c414c27a74c2d`.
  Historical actual import paths, `sys.path`, wall time, host load and global
  execution order were not saved and cannot be retrofitted. The old zero row
  was **no board published**, not a published empty board. Corrections and the
  historical 8 `read_point` calls **per request** (160 per 20-sample arm), the
  recorded 166-byte **progress-only** target and observer overhead are in
  [`backend_notes.md`](backend_notes.md). The target length is a path-dependent
  recorded value, not an independently recomputable or universal byte count.
- [`read_join.test.ts`](read_join.test.ts) is the original red specification,
  not deleted or rewritten: its Git blob remains
  `351f7aac907a53ad7687fab5ae09c9912492673e`. Its former 1-pass/1-fail result
  is a historical author report without a delivered original run log. A later
  retained stdout reports **2 passed**, with a retained exit value of **0**.
  Its app HEAD and complete app/test-source hashes were not recorded: `9f88ca`
  is the author's attribution, not independently recoverable run provenance.
  The retained blob identity does not prove which bytes executed.
- Historical pytest/ruff/strace/browser logs were not delivered with the old
  sample. Old pass/skip counts, push counts and trace descriptions are **author
  reports, not independently verified results**. Their original prose is
  preserved under [`evidence/historical/`](evidence/historical/) for audit;
  its old commands are **not approved** for this isolation-sensitive task.
- Earlier, before this rework, a worker launched cached Chromium without a
  proven private network namespace or explicitly disabled service workers.
  Page routing was not an OS network boundary. Whether that browser made an
  outbound connection is **unknown**: the retained evidence proves neither
  occurrence nor absence. Earlier pre-guard imports likewise did not preserve
  sufficient proof of their data source. Do not represent the full historical
  assignment as proven free of external traffic or real configuration reads.
  No browser was installed.

## Actual chain and single selected storage authority

The following is the recorded source-chain analysis, not independent proof of
which complete frontend tree executed in the retained component stdout. The
classic mounted sidebar/canvas starts at
[`presence.js`](../../frontend/src/runtime/sections/presence.js), delegates to
[`project-coordination-surface.ts`](../../frontend/src/features/project-coordination-surface.ts),
and uses [`project.ts`](../../frontend/src/api/endpoint-registry/project.ts)
for `/api/v4/project/coordination`, `/progress`, `/reports`, history and
deliverables. The retained `lead-office` scene is not the mounted entry.
[`project_brain.py`](../../routes/api_v1/project_brain.py) routes the requests;
[`coordinator_progress.py`](../../lib/conversations/coordinator_progress.py)
owns the owner/project/binding-scoped CAS board and committed history delta.
[`lead_deliverables.py`](../../lib/conversations/lead_deliverables.py) derives
deliverables from board/history, report Turns and artifacts;
[`lead_turn_facts.py`](../../lib/conversations/lead_turn_facts.py) maintains a
reconstructible Turn-delta/tombstone cache. Project Brain's append/fold event
stream and conversation snapshot/event cursors are distinct logical
contracts; push is an invalidation hint. `StorageClient` chooses **one**
authority, either native TofuDB or SQL Sidecar; there is no silent fallback
between them. This assessment measured the SQL/SQLite choice only.

## Guarded backend measurements on `9f88ca`

The retained [`backend_current.json`](backend_current.json) records actual
`lib.__file__`, `server.__file__`, full `sys.path`, per-file app/harness hashes,
UTC interval, host load, four warmups and all 80 measured samples with their
ABBA/BAAB sequence. Actual paths resolved to the **measurement checkout's**
`lib/__init__.py` and `server.py`; complete absolute paths and selected
non-secret environment values are in the JSON; the exact per-request synthetic
project paths are not preserved. A separate offline script
recomputed all four nearest-rank p50/p95 pairs and verified recorded named
source/harness hashes against the then-current files. After the lint-only
self-test comment noted above, it rechecked that recorded hash against the
retained measured bytes and reported the current mismatch.

The fixture makes serial in-process Quart test-client GETs through the real
route and an owned TCP-loopback SQLite Sidecar. Two separately seeded
synthetic projects each have eight tasks, grants and pending Attempts: one
layout links all tasks to one assignment, the other to eight assignments.
Their IDs and outputs differ, so the arms are **not equivalent-output speed
comparisons**. Within each fixed arm/observer condition, 20 samples preserve
the same canonical-decoded response digest. The recorded bracket is
2026-11-27 12:33:20.638731–12:34:45.646175 UTC; start 1/5/15-minute load
averages 14.727/13.387/11.796 and end 13.931/13.525/11.991. Linux 6.8 x86_64,
Python 3.12.2, SQLite 3.46.0, Quart 0.22.0 and pytest 9.1.1 were recorded.

**Recorded size fields for this run only:** response-body lengths and request
target lengths depend on the generated synthetic tmp/project paths. The exact
project paths and raw request/response bytes were not retained, so those
absolute lengths cannot be independently reconstructed and are **unknown**
beyond the stored numeric observations. A fresh path is not evidence of the
old path or old byte counts. Headers and wire framing are excluded.

| Arm / observer | n | nearest-rank p50 / p95 ms | recorded response body bytes (path-dependent) |
| --- | ---: | ---: | ---: |
| shared / observed | 20 | 185.476 / 249.056 | 3,952 |
| shared / unobserved | 20 | 180.337 / 213.380 | 3,952 |
| distinct / observed | 20 | 174.067 / 287.801 | 3,970 |
| distinct / unobserved | 20 | 176.160 / 556.174 | 3,970 |

The recorded ASCII request-target lengths were 209 and 211 bytes respectively;
the samples record empty request bodies. These are observations from that run,
not independently reconstructed raw HTTP bytes. Observed requests had
8 `read_point` calls **each** (160 per observed 20-sample arm); unobserved
requests deliberately have no count. Storage-client attempts per observed
request were 62 or 63, not SQL-statement or physical-round-trip counts.
`perf_counter_ns` includes the synchronous test client, event loop, and storage
work; observed samples also include counting wrappers inside the timer. The
filesystem guard and network strace were active in both modes and could perturb
timing; their costs were not separately calibrated. The unobserved mode is a
noisy reference, not a calibrated wrapper-only or tracer overhead, and nothing
was subtracted.
This one-host synthetic run is not a production p95 or before/after speedup.
The raw JSON's shorter `environment.timer` string is a boundary description,
not an exhaustive list of timed work; the separately hashed
[`backend_current.annotation.md`](backend_current.annotation.md#raw-field-qualification)
records this qualification without modifying the original JSON or stdout; its
SHA-256 is retained in
[`backend_current.annotation.sha256`](backend_current.annotation.sha256). See
[`backend_interleaved_notes.md`](backend_interleaved_notes.md) for details.

A separate **correctness**, not latency, run of the real Quart/SQLite path
checked all titles and complete history for a synthetic unpublished board and
published boards with 0, 1, 8 and 32 tasks. The following uncompressed
response-body sizes are **recorded observations for that run only**, not
universal values. They depend on the generated synthetic tmp/project path;
the exact project paths and raw bodies were not retained, so absolute counts
cannot be independently reconstructed (**unknown**). A recorded data-root path
is not the complete per-case project path; a fresh path cannot restore it.
Headers and wire framing are excluded.

| State | Tasks | recorded progress body bytes | recorded history body bytes |
| --- | ---: | ---: | ---: |
| no board published | — | 442 | not read |
| published board | 0 | 600 | 465 |
| published board | 1 | 811 | 671 |
| published board | 8 | 2,316 | 2,120 |
| published board | 32 | 7,477 | 7,089 |

The owner check substitutes the route's owner seam; it is not a complete HTTP
authentication test. Both its initial and lint-comment reruns passed, and the
latter's fixture SHA and output are retained under
[`evidence/backend-sizes/`](evidence/backend-sizes/).

## Isolation and reproducible commands

No real browser was run in the guarded measurement. The Python launcher starts
via `env -i` with a fresh synthetic root; `sitecustomize` installs before
`lib`/`server` imports. Its self-test denied **one synthetic outside canary**
for open/stat and an external-address connect canary; this is not a test of
all paths. A metadata lookup whose resolved path is exactly checkout `.env`
is made synthetically absent; that does not cover all aliases or symlink
targets. SQLite's temp path is substituted into scratch. `lib` reads two
synthetic configuration canaries under scratch XDG data; pytest later uses a different
scratch `TOFU_DATA_DIR` for its disposable Sidecar.

The actual Python path policy in `isolation/sitecustomize.py` is **not** a
general denial of external open/stat:

- After resolving paths, scratch `_ROOT` is permitted. The canary and its
  parent are denied outside scratch, as are the exact basenames `.env`,
  `server_config.json`, `features.json`, `auth.json`, and `credentials.json`
  outside scratch.
- Subject to those checks, the interpreter base `_BASE = realpath(sys.base_prefix)`
  and `_VENV` (three parent directories above resolved `OWNER_EVAL_PACKAGES`)
  are permitted **before** the checkout rule, including any overlap with it.
  Otherwise the checkout `_REPO` is permitted except its top-level `data`,
  `logs`, `uploads`, `output`, and `.tofu` subtrees and the denied basenames.
  Guard permission remains subject to OS permissions; it does not distinguish
  all configuration filenames or generally separate reads from writes.
- Also permitted are `/usr`, `/lib`, `/lib64`, `/proc`, `/sys`, `/etc`,
  `/dev/null`, `/dev/urandom`, and `/dev/random`. Thus non-denied configuration
  names under permitted roots may be readable. Metadata checks additionally
  permit ancestors of scratch, checkout, venv and interpreter roots and the
  excluded checkout directory nodes themselves; integer descriptors and
  unresolvable/re-entrant paths are not path-confined by this hook. The run did not record every access or exact
  resolved `_BASE`/`_VENV` identity. No real system configuration content was
  intentionally inspected to prepare this correction; historical external
  reads remain unknown.
- Hooks cover Python audit `open`/`os.listdir`/`os.scandir` and wrapped
  `stat`/`lstat`/`access`; native code, other filesystem operations and some
  descriptor/`dir_fd` cases are not confined by these Python hooks. Recorded
  guard events are not a complete access log. The guard is **not an OS
  filesystem sandbox**.

The launcher closes inherited nonstandard descriptors and refuses socket
stdio. Backend seccomp restricts socket families/types, **not destinations**.
The Python socket audit allows connection to an IPv4 loopback port number
recorded by a guarded bind, not proof that the original binder still owns it.
The real Sidecar uses loopback. `strace -f` observes the process
tree. Its final trace parser reports one IPv4-loopback bind, three
IPv4-loopback connects, zero foreign/undecoded IP findings, and 11,752 `sendto`
calls. The parser counts matching calls, not necessarily successful calls, and
its output notes that inherited-FD and payload identity require separate
proof; address-less sends are not individually proven Sidecar or external
traffic. The trace is observation, not prevention of all native
paths, and cannot settle the earlier browser's unknown outbound activity.

The front-end launcher uses a separate, stricter socket seccomp guard after
`env -i`: it denies socket creation/connect/bind/listen, closes inherited
nonstandard descriptors, and permits only unnamed Unix socketpair IPC. Vite
`.env` discovery is disabled and HOME/XDG/TMP paths are scratch. The Node
fixture is not an OS filesystem sandbox; its filesystem accesses were not
exhaustively traced. Test data are synthetic and no real user record is an
intended input.

```sh
# Offline integrity/qualification markers; no performance requests.
sh tests/perf_project_owner/isolation/run_qualification.sh

# Recompute and verify saved samples, source snapshots and network traces.
sh tests/perf_project_owner/isolation/verify_saved.sh

# Synthetic frontend: guard self-tests, 24 component tests, original red test.
sh tests/perf_project_owner/isolation/run_frontend.sh

# Actual Quart test client → disposable SQLite Sidecar; prints 80 samples.
sh tests/perf_project_owner/isolation/run_isolated.sh -q -s -p no:cacheprovider \
  tests/perf_project_owner/backend_interleaved.py

# Guarded ordering/summary/refusal checks and separate delta/owner/restart test.
sh tests/perf_project_owner/isolation/run_isolated.sh -q -s -p no:cacheprovider \
  tests/perf_project_owner/backend_interleaved_selftest.py
sh tests/perf_project_owner/isolation/run_isolated.sh -q -s -p no:cacheprovider \
  tests/perf_project_owner/test_incremental_owner.py
sh tests/perf_project_owner/isolation/run_isolated.sh -q -s -p no:cacheprovider \
  tests/perf_project_owner/backend_sizes.py
```

The frontend `.output.txt` display copies normalize trailing blank lines; exact
stdout bytes are retained alongside them as `.output.txt.gz` with SHA-256s,
which `verify_saved.sh` checks. Other evidence is the retained raw output or a
clearly labeled derived summary.

`$TMPDIR` must already name this task's private scratch parent; the scripts
create a new child and require the existing project Python/Node dependencies.
No dependency or browser installation is performed. The backend's explicit
validity checks are exceptions rather than `assert` or an environment opt-out.
[`isolation/verify_record.py`](isolation/verify_record.py) independently
recalculates the four percentiles, order and selected source hashes from the
retained stdout; it is a parser, not an independent security certification.
It consumes paths named by its input and is not a filesystem sandbox: do not
run it on arbitrary untrusted records. The separate qualification checker
validates fixed artifact hashes, selected stored fields, a synthetic tamper
canary and basic documentation markers; it does not establish runtime behavior,
HTTP payload bytes or the semantic correctness of the report.

## Coverage and actual exits

For backend launcher runs, the retained `test-output.txt` contains pytest
output but not the launcher's separate `OWNER_EVAL_TEST_EXIT` line. Where no
`.exit` file is linked, the stated shell exit is the previous task's reported
tool-receipt result, not independently recoverable from that stdout alone.
The later `verify_saved.sh` receipt below is separately captured, not a
replacement for any missing original receipt. Frontend and verifier `.exit`
files are retained where noted.

| Check | Result and retained evidence |
| --- | --- |
| This follow-up: offline qualification check | **16 checks passed, 0 failed, 0 skipped, exit 0**; isolated Ruff **exit 0**. New receipts are in [`evidence/qualification-followup/`](evidence/qualification-followup/). These check synthetic-file integrity and basic markers, not frontend/backend runtime behavior |
| Author-described component suite + synthetic fetch/jsdom | Retained stdout reports **24 passed**, four files, with saved exit **0**; [`components.output.txt`](evidence/frontend-current/components.output.txt). App/test HEAD and full source hashes at execution **unknown**; `9f88ca` is author-reported only |
| Original pre-abort diagnostic in Node environment | Retained stdout reports **2 passed**, with saved exit **0**; [`preserved-red.output.txt`](evidence/frontend-current/preserved-red.output.txt). The preserved test blob does not establish executed app/test hashes or HEAD; `9f88ca` is author-reported only |
| Frontend guard and Node socket probes | both **exit 0**; four network traces and `.exit` files retained under [`evidence/frontend-current/`](evidence/frontend-current/) |
| Interleaved backend fixture | **1 passed, exit 0**; [`evidence/backend-current/`](evidence/backend-current/) contains stdout, guard events, trace summary and full compressed trace |
| Interleaved schedule/refusal self-tests | **3 passed, exit 0** before and after lint-only comment; [`evidence/backend-selftest/`](evidence/backend-selftest/) and [`evidence/backend-selftest-after-lint/`](evidence/backend-selftest-after-lint/) |
| Offline verifier with Python `-O` | valid record **exit 0**; intentionally altered p95 **exit 1**, no output published; [`evidence/backend-current/`](evidence/backend-current/). The prior `verify_saved.sh` receipt was **not delivered**. A later separate run has recorded exit **0**; its raw stdout, exit and SHA-256 are in [`evidence/review-followup/`](evidence/review-followup/) and do not replace the old receipt. The later verifier's actual HEAD is **unknown**; `032325d` is author-reported and its stdout's `app_git_head` is copied from the sample |
| SQLite Turn-delta/owner/clean Sidecar restart | **1 passed, exit 0**; [`evidence/backend-sidecar-check/`](evidence/backend-sidecar-check/) |
| Real API: absent, published empty, 1/8/32 tasks | **1 passed, exit 0** after a lint-only fixture comment; [`evidence/backend-sizes/`](evidence/backend-sizes/) |
| Early guarded backend attempts | `.env` refusal **exit 1** and duplicate synthetic command ID **exit 1**, both retained under [`evidence/`](evidence/); neither emitted accepted samples |
| Isolation startup development | initial seccomp, metadata, random-device and SQLite-temp attempts failed closed (exit 1 or 4); outputs/traces under [`evidence/startup-diagnostics/`](evidence/startup-diagnostics/) |
| Ruff for assessment Python files | two intermediate runs **exit 1** (fixture-name F811, latter retained in [`ruff-current.output.txt`](evidence/ruff-current.output.txt)); final **exit 0**, [`ruff-final.output.txt`](evidence/ruff-final.output.txt) |
| Guarded measurement: real browser / TofuDB / external line | **not run**; not counted as pass or skip. The earlier unisolated browser's outbound activity is **unknown**; the measured SQLite Sidecar did use owned loopback |

The author reports that the frontend fixture exercises empty directory,
controlled slow/pending reads, 500 and simulated disconnect, configured timeout
via a synthetic/fake-clock boundary, online recovery, repeated demand, A→B→A
switching, out-of-order success/failure, reconnect/frame invalidation and a
synthetic 403 removing cached navigation. The retained stdout reports a binding
failure surfaced while two work reads were still pending, but it does not bind
that result to an independently known app/test source. The old fake-fetch suite's
assertions were updated for the then-observed push-generation and failure behavior;
the separate original pre-abort regression was not changed. The earlier
intermediate frontend run reported 15 passed / 2 failed before those fixture
updates, but its raw output was not retained; this is an author report only.
These cases do not prove real transport packet loss, authentication middleware,
or deployed loading behavior. The SQLite test exercises an old read model
plus new/deleted Turns, foreign-owner refusal and **clean Sidecar** restart;
it is not a Coordinator session restart or async Worker recovery.

## Acceptance status and next verification

1. **Partial:** retained stdout describes frontend component tests whose
   executed app/test source identity is unknown; Quart/SQLite was measured at
   a separate backend boundary. T0 user action, T1 visual content, full final visual
   consistency, renderer memory and browser main-thread long tasks are
   **unknown**; no end-to-end browser/API/SQLite timing is claimed.
2. **Partial:** the retained synthetic frontend output and author-described
   slow/error/timeout/reconnect/switch/owner and stale-response cases are not
   independently bound to an app/test HEAD; the author's `9f88ca` attribution
   is unverified. The bounded stdout does not demonstrate persistent loading
   with zero pending, but cannot establish its presence or absence on current
   main under real browser/network conditions. This follow-up did not rerun
   them on the delivered tree. Real packet
   loss, SSE disconnect, long-running Workers, session restart and async
   recovery remain unverified.
3. **Met only for the stated synthetic fixed workload:** 20 repetitions per
   condition, nearest-rank algorithm and raw ordered samples retained. The
   harness's explicit correctness checks and separate arithmetic verifier do
   not establish an independently reviewed production benchmark.
4. **Partial:** this directory contains only assessment/fixture/report data and
   retained command outputs. The guarded backend trace parser reported no
   foreign/undecoded IP findings within its stated limits; the old unisolated
   browser's outbound activity is unknown. The earlier
   independent frontend review returned **FAIL**; this rework addresses the
   reported test/claim issues but has not yet passed the parent Coordinator's
   independent correctness and overclaim review loop.
