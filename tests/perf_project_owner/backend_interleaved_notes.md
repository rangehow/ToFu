# Current interleaved synthetic backend measurement

The new record is [`backend_current.json`](backend_current.json); it does not
overwrite [`backend_before.json`](backend_before.json), repair missing
historical provenance, or demonstrate an application speedup. Actual
application HEAD recorded during the backend run was
`9f88ca2167fcd5dec94e27e1cb4f320a449102f9`; this does not establish the full
source identity of the separate frontend runs. App source hashes and the exact
**separate harness content hashes** are embedded in the new record. The
harness was uncommitted at measurement time. The recorded Git clean check
covered tracked changes only under `lib`, `routes`, `contracts`, `server.py`,
`runtime_guards.py`, and `bootstrap_pkg`; untracked files and other first-party
roots were not covered. The named sources and loaded-module hashes are on-disk
bytes, not a complete attestation of all dependencies, loaded bytecode or
Sidecar child imports. See [`backend_current.annotation.md`](backend_current.annotation.md)
for raw-field and later-checkout qualifications. After capture,
one Ruff-only comment was added to `backend_interleaved_selftest.py`. Its
measured SHA was `bc917cde3fcfcd7acf6f09821a9ad596952c621ca58724d6ad81f6792e886335`;
its current SHA is `f16a892c708c77438109fb99bb403ffca896d28817e80d5a9b4c92dd8ed9ea43`.
The exact measured bytes are retained at
`evidence/backend-current/backend_interleaved_selftest.measured.txt`; the
verifier reports the mismatch and verifies that snapshot against the record.

## Workload and timing

Two separately seeded synthetic projects each have eight tasks, eight grants,
and eight queued Attempts; no Worker, model, real user, or browser executes.
The shared arm's eight tasks reference one assignment, while the distinct arm
references eight. IDs, project paths, links and responses differ, so these are
**not identical-output speed comparisons**. Within each arm/observer condition,
20 fixed-workload serial GETs have the same canonical-decoded JSON digest.

There were four warmups and 80 measured in-process Quart GETs, scheduled in
ABBA/BAAB arm order, with observer mode alternated and the global sequence
saved. Seeding order remains fixed shared then distinct. `perf_counter_ns`
spans `client.get`, including test-client/event-loop and real SQLite Sidecar
work. It excludes setup, seed creation, wrapper installation, post-read JSON
inspection and report serialization. Observed runs wrap `read_point` and
storage-client `_attempt`/`_pipeline` *inside* the timer; unobserved runs omit
those wrappers. The filesystem guard and **strace** were active in both modes
and could perturb timing. The original JSON `environment.timer` text names the
timing boundary but omits these components; the separate annotation supplements
it without rewriting the original JSON or stdout. Differences between observed
and unobserved arms also include cache, scheduling and noise; they do not
calibrate wrapper, guard or tracer cost, and nothing was subtracted. Storage
attempts are client attempts, not SQL statements or proven physical round
trips; health checks can add one.

The measured body bracket was 2026-11-27 12:33:20.638731–12:34:45.646175 UTC;
1/5/15-minute load averages were 14.727/13.387/11.796 at start and
13.931/13.525/11.991 at end. These timestamps exclude pytest, app and Sidecar
startup but include seeding and measurement. Linux 6.8 x86_64, Python 3.12.2,
SQLite 3.46.0, Quart 0.22.0 and pytest 9.1.1 were recorded. The test
configuration sets `TOFU_MLOCK=0`; the Sidecar is a real disposable SQLite
process, contacted over owned TCP loopback. This is not real browser/network
latency or a current production baseline.

The following absolute response-body lengths are **recorded observations for
this run only**, not independently reconstructed bytes or universal values.
They depend on generated synthetic tmp/project paths; the exact project paths
and raw bodies were not retained, so independent recomputation of the absolute
lengths is **unknown**. A fresh path cannot represent the old path.

| Arm / observer | n | nearest-rank p50 / p95 ms | recorded response body bytes |
| --- | ---: | ---: | ---: |
| shared / observed | 20 | 185.476 / 249.056 | 3,952 |
| shared / unobserved | 20 | 180.337 / 213.380 | 3,952 |
| distinct / observed | 20 | 174.067 / 287.801 | 3,970 |
| distinct / unobserved | 20 | 176.160 / 556.174 | 3,970 |

The stored target-length fields report 209 bytes for shared and 211 bytes for
distinct, with empty request bodies recorded. These path-dependent target/body
lengths apply only to that run; the exact project paths and raw HTTP targets
and bodies were not retained, so their absolute reconstruction is **unknown**.
They exclude headers and wire framing. Each of the 20
**observed requests** per arm recorded 8 `read_point` calls (160 per arm),
with 1 versus 8 distinct IDs. Unobserved requests deliberately have no call
counts. Within shared observed samples, 13 had 62 storage-client attempts and
7 had 63; distinct had 17 at 62 and 3 at 63. This is one host and one run, with
large outliers and no inference about deployed timing.

## Isolation and evidence

Reproduce from this checkout (the runner creates its own private scratch under
`$TMPDIR` and uses existing dependencies):

```sh
sh tests/perf_project_owner/isolation/run_isolated.sh -q -s -p no:cacheprovider \
  tests/perf_project_owner/backend_interleaved.py
```

The launcher uses `env -i`, scratch HOME/TMPDIR/XDG and synthetic configuration
canaries. `sitecustomize` installs before application imports; it denies the
specific synthetic external canaries, selected basenames, and some path
categories while permitting system/interpreter and other roots. Its precise
scope and gaps are listed in the [main report](README.md#isolation-and-reproducible-commands).
The Python socket audit allows IPv4 loopback port numbers registered by a
guarded bind; that registry does not prove continuing live socket ownership.
A metadata lookup whose resolved path is exactly checkout `.env` appears
absent; other aliases are not covered by that substitution. It also substitutes
a scratch-only SQLite temp path; these are
test safety seams, not production changes. It closes inherited nonstandard
file descriptors, refuses socket stdio, and applies seccomp to restrict socket
families/types. An `strace -f -e trace=network -s 0` covers the process tree.
Python audit hooks do **not** confine native code, and the kernel trace is
observation rather than prevention of every possible native path. No browser
was launched in this rework. The final trace parser reported 1 IPv4-loopback
bind, 3 IPv4-loopback connects, zero foreign/undecoded IP findings and 11,752
`sendto` lines. Address-less sends and descriptor/peer identity are not
individually established by that summary, so it is not proof that every send
was Sidecar traffic or that every possible external path was prevented.

[`evidence/backend-current/`](evidence/backend-current/) retains the synthetic
pytest output, guard events, trace summary and complete compressed network
trace plus the uncompressed trace SHA-256. The retained pytest output reports
**1 passed**, and the previous task tool receipt reported exit **0**; that
shell exit was not separately retained in the output file. A separate offline
verifier recomputed all four nearest-rank pairs from the 80 samples, checked the
sequence and selected app/harness file hashes, and extracted the JSON. The
prior `verify_saved.sh` tool receipt was not delivered with the files; a later
separately captured invocation and its exit are in `evidence/review-followup/`.
The later stdout does not record its executing checkout HEAD: `032325d` is an
author report and the output's `app_git_head` is copied from the old sample.
The new fixture's checks use explicit exceptions, not `assert` or an opt-out
switch. With Python `-O`, the standalone verifier accepted the valid record
(exit 0) and rejected a deliberately changed p95 (exit 1, no output published);
both outputs and exit codes are retained. The first guarded benchmark startup
failed on a protected checkout `.env` (exit 1); after the guard made it synthetically absent, an intermediate
run failed on a duplicated fixture command ID (exit 1); both outputs and
traces are retained under `evidence/`.

This fixture's source-level warning was written before the loopback policy was
clarified. The evaluation policy forbade real external networking and the
local TCP Sidecar was necessary, but backend seccomp does **not** enforce
network destinations and native code is outside the Python audit hooks. The
trace provides only the bounded observations described above. Neither the
intended policy nor a guard self-report is an independent review. Platform
correctness and claim-scope review remains pending.
