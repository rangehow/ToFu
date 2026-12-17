# WAL barrier scheduling and page-read attribution

This contract owns `packages/tofu-db/src/wal.rs` barrier scheduling and the
page-read sub-stages in `packages/tofu-db/src/entity.rs`. Durability witnesses
remain generation-bound as defined in [native storage](STORAGE_TOFUDB.md).

The deterministic group-write fixture waits for each queued committer to acquire its
WAL witness before it releases the held physical write. A torn group must fail
acknowledgement for those witnesses and preserve the already acknowledged prefix.

## Problem, decision and alternatives

A condition-variable notification is not retained while the WAL worker is in
fsync. The worker previously slept unconditionally after syncing its captured
prefix. Writes posted during fsync, or between that sync and sleep, could wait
for the idle interval even though the worker already had pending work.

Before sleeping, the worker now checks requested versus synced length while
holding the same state mutex used by append notifications. Pending work causes
an immediate next iteration. Stop still wins; a latched I/O error prevents a
busy loop. The next iteration captures the current generation afresh: a sync
of the old path cannot credit successor bytes. The durable-witness boundary,
strict acknowledgement, Normal loss bound and configured interval are unchanged.

Alternatives rejected: shortening the interval spends idle resources without
closing the notification window; treating a notification as durability credits
bytes that have not been synced; spinning after an I/O failure hides a latched
failure and burns CPU. No permanent worker or memory cache is added.

`wal::tests::barrier_rechecks_writes_arriving_between_sync_and_sleep` pauses the
actual worker after a real sync, posts another framed record, then resumes it.
With a one-second interval the old worker times out at 250 ms; the corrected
worker covers the second witness and both exact records survive simulated crash.
The test seam is an empty closure in production and retains real VFS calls.

## Group commit

The process-wide `durability.walAppend` metric counts validated submissions
at `ActiveLog`. A single record or a durability group adds one attempt,
including a submission refused by the writer. This covers reference commits,
ordinary transactions and groups equally. Counting at the ordinary transaction
caller missed reference-based entity commits and the entire group path.
Queued frames, physical writes and synchronizations have separate counters.
The [isolated accounting test](../packages/tofu-db/tests/wal_accounting.rs)
keeps other tests' appends out of its measurements.

Both tiers already group commits: commits wait outside the authority mutex,
and the barrier worker (Strict: one vectored write plus one `fdatasync`) or
the Normal writer (one vectored write) takes every frame queued so far as
one batch. No batch size, linger timer or cap applies. The
`wal::buffer_tests` group specifications pin it, and the measured
commits-per-write ratio with its utilization explanation lives in
[the performance charter](STORAGE_PERFORMANCE_CHARTER.md#tofudb-hot-paths-on-the-production-dolphinfs-client-2026-11-15).

Each explicit durability group reaches the worker queue or the inline VFS as
one submission. Submitting frames separately let a worker capture the middle
of a group. It also let a later inline space refusal claim that nothing was
written after an earlier record had reached the file. That claim would allow
the authority to reuse the group's sequence numbers without reopening.

The queue owns a single copy of the group and publishes its final byte offset
under one lock. Frame metrics still count every record. With a disabled buffer
or a failed allocation the complete group goes to one vectored-write loop.
Only an error before **any** byte of this submission reached the file can
carry the no-write proof. A later error fences the engine until recovery,
which can keep a complete but unacknowledged prefix. Splitting a group across
queue and fallback would require reconciling independent partial-write
outcomes. The `wal_group_` tests in
[wal_buffer_tests.rs](../packages/tofu-db/src/wal_buffer_tests.rs) cover
both fallback modes, strict acknowledgement, byte identity and crash recovery.

Borrowing a prepared batch from the sequencer required copying each encoded
envelope into transaction history and its block IDs into the result. The
sequencer now keeps the response channels and the byte totals from group
admission. It hands ownership of the prepared transactions to the engine,
which moves the buffers into their destinations after a successful WAL
submission. The sequence order and the group totals survive the handoff.
Reference commits also reuse the shared verified read for durable blocks
and authority roots. They discard the handle after the check. Skipping
the read would hide a missing or corrupt block before submission.

## Visibility follows acknowledgement

Problem: group commit moved the physical WAL write off the authority, but
every commit still replaced the published query view under the writer, before
its frame was acknowledged (Strict: synced; Normal: written by the
`tofu-db-wal-writer` thread). During a log stall a reader could answer from a
commit whose frame a process kill would erase: on STORAGE-PRESSURE-COMPARE-1's
kill schedule a `turn.sync.changes` head appeared 43 ms after its WAL write was
held and was gone after restart. Commit-watch hints, the authority fallback
for queries and refusals computed on a preparation replica leaked the same
unacknowledged state.

Decision: nothing answers from a commit before the acknowledgement point its
own response waits for.

- `entity_query_view.rs` stages each publication with the WAL witness it
  covers. A read first promotes the newest staged publication the barrier
  acknowledges (`WalBarrierShared::acknowledges`, the predicate of
  `wait_acknowledged`), then pins it as before. A command's response is
  acknowledged before it is sent, so any later read sees it
  (read-your-writes); a query during a stall sees the last acknowledged state
  instead of blocking. Cached answers (`try_cached`) promote without blocking
  and refuse when they cannot tell.
- Each staged root, and the readable root while anything is staged, holds a
  snapshot pin taken under the writer: the writer has moved past them, so
  reclamation must not outrun their readers. Promotion releases the pins it
  supersedes after the swap; nothing stays pinned once all is acknowledged.
  `system.metrics.publishedReadView.unacknowledgedViews` counts staged views.
- Commit rehearsals (`try_build_latest`) keep validating against the newest
  publication: they answer no reader, and an older root than the command's
  own snapshot would only refuse it spuriously.
- The authority fallback for queries waits for the witness it captured;
  parallel-lane refusals and commit-watch answers (`worker_control.rs`) wait
  for everything requested so far (`wait_requested_acknowledged`), which
  covers the state they report.

Commands still execute and take effect under the writer at once: a renewal or
claim during a stall commits (its frame queues) and later commands, claims
included, see it; only readers wait for acknowledgement. No knob, batch size
or timer is added; the barrier, its tiers and `MAX_BARRIER_WAIT` are
unchanged.

Alternatives considered: (1) make every read wait for the acknowledgement of
the snapshot it reads — correct, but a stalled write then blocks every reader
of every key, which `test_wal_stall_liveness` forbids; (2) keep only the
newest unacknowledged view instead of a queue — under steady load the newest
view may never be acknowledged when a read looks, so readers fall arbitrarily
far behind and lose read-your-writes; (3) publish from the barrier threads
when they advance the frontier — puts view replacement and pin release on the
WAL writer's critical path and still needs the reader-side check for the
frontier updates outside those threads (inline appends, rotation); (4) write
the frame under the writer again — reintroduces the 2026-11-07 renewal
fencing that group commit removed.

Measurement (2026-11-17, `packages/tofu-db/tests/bench_suite.rs --scales 1,3 --duration
120 --seed-scale 0.5`, Normal tier; A = engine at `8683b837b5`, B = this
change; legs A1 B1 A2 B2 B3 A3, each from its own source export): every leg
had zero errors and the same completed work (3x events 5,520-5,523 in the calm
legs). Host load rose from 7 to 72 during B1/A2, which moved both of them
equally; in the calm pair B3/A3, 3x `turn.event.record` p50/p99 was
1.13/62.7 ms vs 1.13/56.4 ms, `record.get` 0.21/0.70 vs 0.21/0.69 ms,
`turn.sync.changes` 0.36/1.56 vs 0.37/1.58 ms, `worker_job.heartbeat`
0.32/1.04 vs 0.32/1.25 ms, `engine_commit` 0.091 vs 0.082 ms and engine CPU
25.4 vs 25.2 s. The commit path is not materially slower; per-read promotion
cost is below the harness's resolution.

Verification: `entity::query_view_tests::a_reader_never_sees_a_commit_a_crash_before_its_acknowledgement_erases`
(deterministic VFS: queued Strict frame, read, crash, reopen) fails on the
previous engine (the reader saw the erased value) and passes;
`acknowledgement_publishes_the_newest_covered_root_and_releases_its_pins`,
`worker_control::tests::a_watch_answers_only_after_the_wal_acknowledges_the_change_it_reports`,
`server::tests::stalled_wal_write_never_holds_the_authority_against_renewals_claims_or_reads`
and, against a built engine, the owning crate's test suite
(including a SIGKILL during the stall) and `test_wal_stall_liveness`.

## Background writes do not delay the WAL barrier

Problem (2026-11-18): production's 15-22 s storage-wide pauses line up with
WAL barrier deadline misses and slow `stat` calls on the DolphinFS volume, and
the engine's own background work (history promotion on the maintenance and
overlay-drain threads, pack adoption) writes about 100 MB/s to that volume
against about 4 MB/s of WAL. The question was whether that work queues the
WAL write or fdatasync behind it.

Decision: no engine change. Measured on scratch directories of the same
DolphinFS volume (never the live store), nice 19, with a production-health
guard:

| Measurement | Background off | Background on |
|---|---|---|
| WAL emulator (100 KB pwrite + fdatasync, 23/s; 4 off legs, 2 at 31 MB/s, 2 at 104 MB/s of read+write+fsync+rename+60 s-parked-unlink segment traffic, 90 s each) fdatasync p50/p99/max | 0.98 / 3.5 / 74.4 ms (n=8,292) | 0.91 / 1.4 / 6.6 ms at 31 MB/s, 0.93 / 1.7 / 11.7 ms at 104 MB/s |
| Same, stalls of 1 s or more | 0 | 0 |
| Certified engine (`f9cddf19`, production tier Normal), `tofudb_load_test` 1x for 150 s, 5 arms without and 2 with +100 MB/s segment traffic: `wal_barrier_sync` mean | 0.07-0.12 ms in 3 arms, 1.0 and 5.2 ms in the two arms at 16:26 and 16:29 | 0.10 and 0.12 ms |
| Same, operations of 1 s or more | 0, 0, 6 kinds (max 5.7 s), 9 kinds (max 9.6 s), 0 | 0, 0 |

The only stalls came in arms with no added background traffic, and the
16:26 one coincided with a 1.6 s `vfs_sync` plus 0.4 s `vfs_open` in
production's rotation (`authority_hold`, 08:28:36 UTC): two engines with no
shared file stalled together. Production's own per-second samples over 10 min
showed WAL write 0.6-0.7 ms and acknowledgement wait about 0.45 ms whatever its
background rate (93 vs 116 MB/s halves, Pearson -0.02 against sync time).
The pauses are volume-side: the DolphinFS (BeeGFS) client and cluster are
shared with other tenants and hosts, and during past pauses a plain `stat`
from another process took 9-13 s.

Alternatives rejected: pacing background writes or making them yield to a
pending barrier (no measured contention to remove, and pacing needs a rate
knob); moving the WAL off the volume (a backend or durability change).

## Performance anchors

`wal_barrier_sync` measures each worker fsync; the `wal_barrier` component
separates it from connection execution. `wal_barrier_reschedule` calls count
pending-prefix rechecks that avoid sleeping; its tiny elapsed duration is not
queue latency. Existing `wal_barrier_wait` remains the caller's witness wait.

`load_node` now has nested `entity_page_cache_read_wait`,
`entity_page_source_read`, `entity_page_decode`, and
`entity_page_cache_write_wait`. Cache wait spans end on acquisition, before
lookup/insertion. Source read includes verified backend resolution, not only
physical I/O. Decode covers directory/page decoding. Timers measure elapsed
time, not CPU time; inclusive totals must not be added together. The profile
report classifies both cache-lock stages as waits. All stages keep the existing
bounded content-free counters and optional request retention.

## Rejected decoded-page probe specialization

Problem: default-off decoded-page cache hits still execute two timing intervals
and eight shared timing-counter updates. A const-specialized candidate skipped
hit clocks/counters and kept source-miss verification, decode, insertion and
miss timers. Sampled hit/miss fields added 16 bytes per record. Current runtime
keeps its original timers, counters, cache algorithm, scope, quotas and format:
neither candidate below is adopted, so there is no resident/persistent growth.

Decision: reject both runtime candidates after paired performance controls.
The inlined version passed 1,583 tests with two pre-existing ignores and made
800,000 exact native single-caller reads about 3.2% faster with 2.8–3.2% less CPU.
A separate 640,000-read eight-caller array control regressed CPU 1.1%/0.3%
(materialized/overlay). The second version changed only the load-node entry
annotation to non-inline, passed the same full suite against its own source,
and improved selected native scalar/array controls. Its SDK corpus nevertheless
regressed float-plus-text CPU 8.7% in the first cohort and 7.9% in an independent
eight-leg followup; numeric boundaries and other adverse legs remain recorded.
The followup also improved simple scalar/parallel shapes, so this is a mixed
tradeoff, not a uniform optimization. SDK and native cohorts use the same
pinned CLI/DSO and exact native bytes/SDK values; broad controls separately
check successful operation contracts against three engines.

Both versions successfully removed default-off cache-hit timing (about 13,000
load calls -> three actual source misses in the array control); enabled spans
and hit/miss work remained coherent. This proves operation elimination, not
end-to-end improvement. Cache/layout/code-generation explanations remain
hypotheses: controls varied and no CPU/assembly attribution proves the cause.
Alternatives defeated: ship solely because counters/allocations fall; discard
negative cohorts; weaken source verification, poison or cache locks; bypass
the embedded worker watchdog to avoid its queue. Both isolated commits and
frozen build/test/performance identities remain in the evidence.

A new bounded diagnostic reads process-wide RUSAGE_SELF before/after isolated
20,000-read single-caller phases, outside their timing boundary. Strict disposable
FUSE authorities and byte-exact C ABI replies are used. Across baseline and
candidate controls, voluntary context switches are about 2.02 per read, system
CPU about 5.7–7.9 us/read and user CPU about 8.9–10.5 us/read. The numbers include
all native threads/background activity; they do not isolate worker wakeup cost,
explain every regression, or prove that direct caller execution would be safe.
They make request/reply handoff a concrete next target while asynchronous hard
watchdog, late-result disposal, panic/poison, deadlines and byte bounds remain.

Experiment setup errors are retained separately: one test assertion required
Debug for RootNode and was corrected without changing runtime types; a native
array probe aborted before loading its DSO because its canonical fixture was
missing. The failed authority/logs remain; successful scalar legs were not
repeated, and the repaired array cohort used fresh parent identities. Neither
setup error is a database regression. All adverse timing/CPU/tail legs,
observer off/16/16/off costs, resource reports, three-engine controls and sources:
`tofudb_page_probes_20261004.json`.

## Defeated publication cohort experiment

A separate caller-led cohort candidate reduced WAL write time and admission
latency but regressed scheduled stream P99 and peak RSS in default-off ABBA.
It is not enabled or integrated. Increased rotation parks are measured;
causal proportions among cache contention, physical merges and maintenance
scheduling remain unproven. Two grouped wire runs closed connections while the
daemon stayed alive; a diagnostic repeat recovered 10,002 exact payloads after
two SIGKILLs. That repeat does not erase the failed runs or certify all tails.
The isolated candidate and raw reports remain named in
`tofudb_wal_barrier_scheduling_20261001.json`.

## Verification and limits

Source `d0bc7a85…` matches the tested CLI and embedded library. Native checks:
1,462 passed, two ignored; profile-report checks: 20 passed. Sequential and
32-session acknowledged bursts each survived two actual SIGKILLs and exactly
10,002 content readbacks. These are finite crash checks, not recovery P99.

Default-off capacity ABBA, 1,000 conversations with four 8-KiB chunks:

| Metric | A1 | B1 | B2 | A2 |
|---|---:|---:|---:|---:|
| Admission P99, ms | 2891 | 2721 | 3049 | 3036 |
| Scheduled stream P99, ms | 5109 | 4318 | 4707 | 4414 |
| Settle P99, ms | 6922 | 6449 | 7063 | 6345 |
| Peak process RSS, decimal GB | 2.136 | 1.985 | 1.989 | 1.986 |

Every leg had zero errors and 1,000 exact content replays; every absolute
latency budget failed. Ranges overlap: no stable end-to-end or memory win is
claimed. Low-load append means likewise overlap. The deterministic scheduling
bug is established independently of noisy capacity improvements.

A separate 1/16 profile retained 750 completed requests with zero drops.
Foreground page-source reads took 4,372 ms of 5,900 ms inclusive page loading;
cache read/write acquisition took 346 ms, decode roughly 0.38 s process-wide.
This prioritizes backend read/materialization analysis, not cache-lock changes.
Identified waits still consumed 98.8% of summed sampled dispatch. The idle-loop
fix does not solve that convoy or establish superiority over SQLite.

## Borrowed WAL framing

Problem: single-record append copied its already encoded transaction into a
second full-size framing allocation under authority. Diagnostic attribution
separated frame copying from CRC, BLAKE3, file writes and barrier notifications.

Decision: calculate the original CRC/hash chain over the fixed header and
borrowed payload, then submit frame prefix, payload and trailer with one
vectored-write loop. Length twins, bounds, hash ordering, append classification,
rotation, strict witness and acknowledgement boundaries remain unchanged.
The single-record path uses three stack views. A group borrows each record's
payload and uses three views per record, avoiding another allocation of up
to 8 MiB of contiguous bytes for an inline write. The test-only `encode`
retains an independent contiguous byte oracle.
`calculate_record_hash` shares the incremental checksum implementation.

RealFile retries Interrupted, advances segment views after short writes and
returns WriteZero when no progress is possible. VFS wrappers and the durability
simulator flatten segments into one original `write_all_at`, preserving their
single encryption/fault boundary. Errors retain the existing ambiguous-append
classification; logical length advances only after write and barrier posting.

Alternatives: keeping a reusable whole-frame scratch buffer retains maximum-size
capacity and still copies bytes; dropping CRC or changing the hash/record format
weakens the recovery boundary or requires migration. Borrowed segment writes
preserve the existing durable bytes and remove the second allocation on RealFile.

The `tofudb_wal_vectored_append_20261006.json`
separates observer attribution from default-off measurements. Isolated 1,000-active
candidate stream P99 was 967.5/999.6 ms against baseline 994.2/1,222.9 ms; the
near-budget second result and an adverse settle tail do not prove stable capacity
or all-scenario dominance. Final combined stream P99 was 1,198/983 ms against
1,211/1,000 ms; one candidate leg still fails 1 s. Six concurrent native updates
are included only in the combined candidate, so this pair cannot attribute all
changes to WAL framing. Four small-matrix legs complete all 16 phases; adverse
history and append legs remain in evidence. A medium three-phase followup
retains a 2.1% adverse history mean and does not establish uniform superiority.
The single-record RealFile path replaces a payload-sized transient
allocation with fixed frame arrays and three IoSlice views; wrappers retain their
original copy. Client RSS observations include application plus embedded engine;
resident/allocated footprint superiority is not established by this slice.

Verification compares every byte with the original encoder at empty, hash-block
and 8 MiB payload boundaries, followed by crash/recovery. VFS tests exercise
short writes spanning segments, empty segments, Interrupted, WriteZero and I/O
errors. A new deterministic nine-cut crash test forces partial frames to disk,
retains the acknowledged prefix, truncates exact residual bytes and retries
successfully. Final source-pinned checks pass 1,585 native tests (two existing
ignores), 38 cross-process tests and 39 original SQL/native application cases.

<!-- Evidence note: former docs/evidence/ artifact snapshots cited here were retired from the tree; cited JSON artifacts remain recoverable from git history. -->
