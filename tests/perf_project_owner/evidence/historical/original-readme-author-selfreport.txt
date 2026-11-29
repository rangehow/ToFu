# Project Coordinator: independent synthetic reliability and performance assessment

This directory is a **measurement fixture, not a production optimization**. Its
inputs are fabricated and its SQLite stores are disposable. It makes no claim
about the latency or health of a deployed instance, the cause of any user's
loading symptom, or relative performance of TofuDB. The measured application
source started at commit `840f739ac4602d9c16114d1f5c94d24413b755d0`.
A later report section records any canonical drift and the exact measurement
revision. No model, real user conversation, credential, log or production store
is an input.

**Isolation deviation:** before a browser guard was added, the fault
worker launched a cached Chromium for one existing and seven new synthetic
browser tests. The new test routed page requests only to its loopback server
and reported no unexpected intercepted page request; the existing test only
intercepted the project API. Service workers were not explicitly disabled and
OS-level outbound networking was not blocked. Browser background or service
worker traffic therefore **cannot be ruled out**. Those runs are not accepted
as compliant browser evidence, and this assessment cannot verify the request's
“no real outbound network at any point” condition. No browser was installed.
A later guard checked for a different, loopback-only namespace and blocked
service workers, but independent review found it did not prove that the
namespace was dedicated or that the browser was confined to it. The browser
fixture has therefore been removed rather than offered as a safe runnable test.
Before removal it skipped seven cases on this host without launching Chromium.

## Identify the surface and authority first

In the classic interface the retained [`presence.js`](../../frontend/src/runtime/sections/presence.js)
adapter mounts two real [`project-coordination-surface.ts`](../../frontend/src/features/project-coordination-surface.ts)
instances: a sidebar and a conversation canvas. The sidebar resolves the
coordinator binding and opens the ordinary coordinator conversation; the
canvas shows its task board, with history and task deliverables read on demand.
The similarly named `lead-office` scene is retained but **not mounted** in this
surface; see [`PROJECT_COORDINATION.md`](../../docs/PROJECT_COORDINATION.md#lead-office-owner-decision-2026-11-12).
The bridge uses [`project-coordination-read-join.ts`](../../frontend/src/features/project-coordination-read-join.ts)
for identical synchronous reads before its queued retirement microtask; a
later microtask in the same task may start another read. It is not an
across-all-time cache.

The typed [`project.ts`](../../frontend/src/api/endpoint-registry/project.ts)
facade names `/api/v4/project/coordination`, `/progress`, `/reports`,
`/progress/history`, and `/deliverables`. The corresponding application routes
are in [`project_brain.py`](../../routes/api_v1/project_brain.py). The board's
owner/project/binding-scoped CAS head and committed history delta are owned by
[`coordinator_progress.py`](../../lib/conversations/coordinator_progress.py);
[`coordinator_task_history.py`](../../lib/conversations/coordinator_task_history.py)
indexes and pages history. Deliverables are a read projection of reports, Turn
facts, board/history and artifacts, not another independent deliverables store
([`lead_deliverables.py`](../../lib/conversations/lead_deliverables.py)).
[`lead_turn_facts.py`](../../lib/conversations/lead_turn_facts.py) keeps its
reconstructible cache current through Turn delta reads and tombstones.

There is one **selected storage authority** beneath `StorageClient`: either
native TofuDB or the SQL Sidecar, not a runtime fallback between them
([`STORAGE.md`](../../docs/STORAGE.md#one-authority)). This does not mean the
board, Project Brain event feed, and conversation Turn stream are the same
logical record. Project Brain's append/fold event authority is `storage_events`
([domain map](../../docs/modules/conversations_project_brain.md#authority-and-identity));
conversation snapshots and event replay have their own owner and cursor
([`conversation_sync_v3.py`](../../routes/conversation_sync_v3.py),
[`conversation-sync.ts`](../../frontend/src/core/conversation-sync.ts)). Push
is an invalidation hint, not a substitute for any of these authorities.

## Layered tests (no browser timing claim)

From the repository root, with the existing project dependencies:

```sh
# Real retained adapter + typed surfaces in jsdom, synthetic request promises.
node_modules/.bin/vitest run --config tests/perf_project_owner/frontend.owner.vitest.config.mjs

# Real isolated SQLite Sidecar, Turn-delta projection, foreign owner, restart.
PYTHONPATH="$PWD" .venv/bin/python3 -m pytest -q -p no:cacheprovider \
  tests/perf_project_owner/test_incremental_owner.py

# Existing neighboring sync/reducer specifications; their transports are synthetic.
node_modules/.bin/vitest run frontend/src/core/conversation-sync.test.ts \
  frontend/src/core/turn-state-sharing.test.ts frontend/src/core/turn-state.test.ts
```

Observed at source `840f739...`: 8/8, 1/1 and 89/89 passed respectively
(the earlier frontend run and its deliberately corrected assumption are
explained below). The Python import resolved to this worktree's `lib`.
Additional synthetic tests, their scopes, and complete results are below.

```sh
# Fixture integrity and benchmark: outputs raw JSON lines; no network/browser latency claim.
PYTHONPATH="$PWD" .venv/bin/python3 -m pytest -q -s -p no:cacheprovider \
  tests/perf_project_owner/backend_selftest.py \
  tests/perf_project_owner/backend_measure.py \
  tests/perf_project_owner/backend_assignments.py

# jsdom + real client HTTP to an owned local synthetic server (not the real backend).
node_modules/.bin/vitest run --config tests/perf_project_owner/fault_vitest.config.mjs \
  tests/perf_project_owner/fault_loopback.test.ts --reporter=dot

# jsdom + mocked fetch, with Linux seccomp denying non-UNIX socket creation.
.venv/bin/python3 tests/perf_project_owner/fault_offline_runner.py \
  node node_modules/vitest/vitest.mjs run --config tests/perf_project_owner/fault_vitest.config.mjs \
  tests/perf_project_owner/fault_surface.test.ts --no-cache --no-fsModuleCache --no-file-parallelism --reporter=dot

# Synthetic owner/ACK checks against a disposable SQLite Sidecar.
PYTHONPATH="$PWD" .venv/bin/python3 -m pytest -q -p no:cacheprovider \
  tests/perf_project_owner/fault_owner_isolation.py

# Separate diagnostic: currently 1 pass and 1 *failure* on the pre-aborted caller.
.venv/bin/python3 tests/perf_project_owner/fault_offline_runner.py \
  node node_modules/vitest/vitest.mjs run --config tests/perf_project_owner/read_join.vitest.config.mjs
```

The benchmark author's three-file run reported **3 passed, 0 skipped, 0
failed**; a separate final assignment run reported **1 passed**. After the
fast-forward to `d24061b61bad0144e7fe88731fe8adb2cb0240a3`, the three benchmark
files plus both SQLite reliability files were rerun together: **5 passed, 0
skipped, 0 failed** in 81.41 s; the sidebar UI fixture was rerun: **8 passed**.
That rerun was a correctness check, not the saved timing baseline. Our own runs
of the loopback, seccomp/mocked-fetch, and SQLite owner tests reported **5, 9,
and 1 passed**, respectively. The subsequently removed guarded Chromium suite
had reported **7 skipped, 0 passed, 0 failed**. The separate pre-aborted join
diagnostic reports **1 passed, 1 failed**. The earlier unguarded browser runs
reported **1 and 7 passed**, but
are excluded from compliant evidence for the reason above. The benchmark had
an earlier unused-fixture lint failure, fixed before its reported ruff pass;
the earlier frontend assertion failure is explained below. No performance
assertion is needed to print a passing latency: `require` enforces validity
with explicit exceptions, and its `-O` self-check verifies that specific
mechanism. No environment switch disables the measurement validity checks.

The jsdom adapter test replaces network ports with controlled promises, denies
`fetch`, XHR, WebSocket and EventSource in that fixture, and substitutes the
unrelated Router/group owners. It is not a real browser, real HTTP, or complete
page-to-database run. With a fabricated empty directory there were no project
requests. On one nonempty project there were initially three distinct fixture
requests (binding, progress and report), shared by the two surfaces. While
optional responses remained pending, a resolved binding made the lead row
clickable but its label still said loading; it settled after the optional
responses. Switching A→B aborted A's signals and ignored A's deliberately late
response. A rejected binding showed an error without retries on ordinary list
refresh, and only an explicit retry started a new binding read. A rejected
progress read was distinct from an empty board. Three repeated create clicks
while pending caused one synthetic mutation; failure was exposed before a new
click retried it. These are component observations, not HTTP request counts
from a real browser.

Three push signals during the initial flight produced three calls **per kind**:
one initial and two follow-ups. The first draft expected exactly one shared
follow-up and failed (7/8); that expectation exceeded the actual join's
synchronous-before-retirement sharing boundary. The current fixture records
counts and checks a bounded follow-up and no subsequent spontaneous request
during its microtask drain, without calling the original expectation a product
regression. The observation may motivate further study;
it does not establish the user's production loading root cause.

The isolated Sidecar test creates synthetic report Turns and checks an old
read-model against a complete lane walk after a new report and after a deletion
tombstone; it checks a second owner is refused. It then cleanly stops and
restarts the **SQLite Sidecar**, discards the reconstructible fact cache, and
compares the rebuilt view with the pre-restart view and full walk. Relay, push,
and artifact-list ports are inert in this fixture. This is not a Coordinator
session restart, real SSE reconnect, native authority, crash/power-loss, or
full UI integration test. The neighboring 89 tests exercise actual sync and
reducer code with synthetic snapshot/stream transports, including stale pages,
queued events and reconnect/reset; they are not network performance evidence.

## Before measurement: synthetic Quart and SQLite, not production

Complete per-request data and source hashes are retained in
[`backend_before.json`](backend_before.json), with the detailed procedure in
[`backend_notes.md`](backend_notes.md). The source commit was
`840f739ac4602d9c16114d1f5c94d24413b755d0`. On Linux x86_64, Python 3.12.2,
SQLite 3.46.0 and a supervised isolated SQLite Sidecar, each series has one
warmup followed by 20 serial in-process Quart test-client GETs. `perf_counter_ns`
measures the test-client call including its event-loop overhead, but not setup,
seeding, or post-read JSON inspection. p50/p95 use nearest rank:
`sorted(samples)[ceil(p*n)-1]`. A separate script recomputed all **18 pairs**
from the 360 raw HTTP-200 samples and matched the source/fixture hashes at
that time. After capture, one trailing space was removed from
`backend_assignments.py` line 143. The captured fixture SHA remains
`2eeb8d4217345b87b2abada72d90ba4a0fe8edb2c88c484e9aa6120edc93f7ca` in the
raw JSON; the current file SHA is
`e188986cf507a01dd34f53380166dd8b44b2598a7d8521136f56d46d510fc673`.
Restoring that one space reproduces the recorded hash; no measured sample was
rewritten. The other measured-source and shared-fixture hashes matched.

| Synthetic in-progress tasks | `/progress` p50 / p95 ms | Body B | `/progress/history` p50 / p95 ms | Body B |
| ---: | ---: | ---: | ---: | ---: |
| 0 | 3.15 / 4.90 | 408 | 4.15 / 6.39 | 431 |
| 1 | 12.54 / 15.15 | 769 | 7.63 / 9.20 | 637 |
| 8 | 25.70 / 28.36 | 2,278 | 13.84 / 17.32 | 2,086 |
| 32 | 61.31 / 64.69 | 7,438 | 35.56 / 37.41 | 7,055 |

The bytes are uncompressed response bodies, not headers or wire bytes; request
target sizes and each sample's storage attempts are in the JSON. At 32 rows,
progress normally made 14 observed client transport attempts, occasionally 15
with a concurrent health check: neither count is an SQL statement count or a
proven number of physical round trips. This is one host and one run, not today's
production baseline or a before/after improvement.

A separate fixed-order synthetic fixture used eight real grants and queued
Attempts, without executing Workers. Eight tasks linked to one assignment
observed 8 `read_point` calls (1 distinct ID), normally 62 client attempts and
p50/p95 66.88/71.56 ms. Eight tasks linked to eight distinct assignments
observed 8 `read_point` calls (8 IDs), normally 62 attempts and 65.10/72.05 ms.
The links and response bodies differ deliberately; these arms are **not** an
identical-output speed comparison. They are useful for a later same-fixture
before/after run at an explicitly fixed source revision.

The backend fixture injects one history-index interruption **after** a real
board CAS: a stale index is overlaid with the committed delta before and after
a clean Sidecar restart, and the next board write repairs it. Separately it
writes synthetic Project Brain events through the real authority, reaches the
source-defined checkpoint, restarts SQLite, and rebuilds the exact projection
from the checkpoint and three tail events. This is not a session restart, a
power-loss/crash test, or proof of running Worker recovery.

## Failure, cancellation and pending evidence

The jsdom/real-loopback-HTTP test holds three synthetic HTTP responses. Loading
was visible with 3, then 2, then 1 Node fetches still awaiting response headers;
when the binding resolved the row was already clickable. It stopped showing
loading after the final response. A real loopback 500 and a deliberate socket
drop exposed an error after no fixture fetch remained awaiting headers; an
online signal caused one successful recovery read set. The actual configured 12-second client
deadline aborted a held local request and the synthetic server observed socket
closure. Switching project cancelled three held old requests. The server and
responses are test-owned, not the app backend or production network.

For that particular loopback rerun, `strace -f -e trace=network -s 0` recorded
27 IP connect/send destinations, all loopback, and no other such destination.
That trace does not apply retrospectively to the earlier browser runs. The
seccomp-run mocked-fetch cases additionally cover delayed/rejected reads,
non-cooperative late responses, teardown, and 60 seconds on a fake clock after
failure without an unsolicited request. Seccomp denies new non-UNIX socket
creation but does not itself close inherited connected descriptors or forbid
UNIX proxies; it is not a complete network sandbox. One management-workspace
fixture observed a failed binding still displaying loading while its two already-started
work reads remained pending; the error appeared when both settled. This is a
reproducible **component** observation, not proof of the user's actual case.

## Independent frontend review and unresolved regression

An independent reviewer returned **FAIL**, not a pass. Its findings included
insufficient proof of browser confinement and seccomp coverage, a mock timing
observation that needed synchronization, the precise join microtask boundary,
a pre-aborted caller starting a read, a too-broad no-retry claim, and a
fetch-at-headers counter being described as full HTTP completion. The browser
fixture was removed; the mock now checks pre-aborted signals, waits for the API
binding promise to settle before observing the management view, and checks a
60-second fake-clock interval without a spontaneous retry. The report now
labels the fetch counter and isolation limits precisely. These subsequent
changes have **not** been independently re-reviewed here; the parent
Coordinator's platform correctness/overclaim review remains pending.

The reviewer also probed the production join: it invokes the underlying `read`
before testing an already-aborted caller's signal
([`project-coordination-read-join.ts`](../../frontend/src/features/project-coordination-read-join.ts)).
The separately runnable [`read_join.test.ts`](read_join.test.ts) requires no
underlying start for a pre-cancelled caller and currently reports **1 passed,
1 failed**: the actual start count is 1, not 0. This is a component-level
cancellation issue; whether it causes the user's loading symptom is unknown.
No production code was changed to make the test pass.

## Explicit gaps

A real-browser T0 (user action) → T1 (visible content), final visual consistency,
main-thread long tasks, renderer memory and real HTTP/SQLite composition were
not measured here. A Playwright headless shell exists, but `unshare --user
--map-root-user --net` failed with `Operation not permitted`; a cached browser
is not evidence of network isolation. Do not install a browser or use a real
profile to fill this gap. A future run needs an independently verified
network-isolated browser, an owned local synthetic service, external request
blocking and service workers disabled; application request interception must
not be described as OS-level isolation. TofuDB, production routes/latency,
actual long-running Worker execution, session restart/async Worker recovery, and
real packet loss or persistent loading in production are unknown in the
present evidence. A controlled unresolved promise is not proof of network
latency or production failure.

## Acceptance and review status

1. **Partial.** Real front-end modules were exercised with controlled promises
   and with real loopback HTTP to a synthetic server; real Quart requests and a
   real disposable SQLite Sidecar were measured separately. There is no one
   measured real-browser → real API → real SQLite journey. T0/T1, final visual
   consistency, browser memory and main-thread long tasks remain unknown;
   request counts, byte definitions, environment and saved raw samples are
   reported above rather than inferred.
2. **Partial.** Empty data, delay, synthetic 500/drop, a real local timeout,
   cancellation, reconnection signals, duplicate demand, stale response,
   owner isolation, old read-model plus new/deleted Turns, and a clean Sidecar
   restart are covered at the stated layers. Real packet loss, an actual SSE
   disconnect, a running long Worker, Coordinator session restart and async
   Worker recovery are not. In the reproducible component cases loading
   corresponded to outstanding synthetic/loopback reads; a binding failure in
   the management view waited behind two still-pending work reads. We cannot
   determine whether persistent loading occurs in the deployed product.
3. **Met for a synthetic backend baseline only.** All 18 sets of 20 saved samples
   have independently recomputed nearest-rank p50/p95; the two linked-assignment
   arms deliberately have different links and are not an equivalent-output
   speed comparison. No production baseline or speedup is claimed.
4. **Partial; isolation deviation.** This directory holds reproducible test,
   fixture, raw-data and report files; production source is not changed by the
   assessment. The removed guarded browser suite had returned **7 skipped, 0
   passed, 0 failed** on this host. Earlier pre-guard Chromium was launched without
   proven OS isolation or disabled service workers, as disclosed above, so
   “no real outbound network was initiated” is **unverified for the full
   evaluation**, not a pass. The parent Coordinator's independent correctness
   and overclaim review is pending; this report does not claim that review
   passed.

The baseline was captured at `840f739ac4602d9c16114d1f5c94d24413b755d0`.
The worktree was subsequently fast-forwarded to
`d24061b61bad0144e7fe88731fe8adb2cb0240a3` to include concurrent canonical
changes. The explicitly listed coordination surface, API, board/history,
deliverable cache and Project Brain source files were unchanged between those
commits; other conversation presentation and task files did change. Therefore
the saved timings remain labeled with the **measured** old SHA; the source
comparison is not proof of whole-application equivalence. See the checkpoint
receipt for the assessment's final parent/source revision.
