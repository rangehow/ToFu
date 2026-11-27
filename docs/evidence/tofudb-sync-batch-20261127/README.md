# TofuDB cutover: batch conversation-sync-event restore

Status: historical 2026-11-27 measurement on the then-current snapshot.
The 72-domain window figures below were projections for that workload, not a
current production cutover qualification. Current workload, complete window,
and readiness are **unknown** without a separately authorized new rehearsal.
The snapshot came from `docs/evidence/tofudb-cutover-measurement-20261126`.

Scope: the snapshot and a fresh target authority under
`/mnt/rangehow/github-recovery-2026-11/tofudb-sync-batch-bench-20261127`.
Production was not written, stopped, or reconfigured by this measurement.

## 1. What was single-row

Before this change the contract declared only
`migration.conversation.sync.event.restore` for the domain
(`contracts/tofudb_ir_v1.json`, `conversationSyncEventOperations`). The
importer therefore called `_import_document_domain` without a `restore_batch`
hook (`lib/storage_authority_sql/migration/tofudb_migration_import.py:5934`),
so its loop sent one `_command` per row (`:1259`, `:5550`). The native handler
restored one row and committed it (`packages/tofu-db/src/turn/sync_event_migration.rs`,
`"migration.conversation.sync.event.restore"`). That strict commit is the
dominant cost: the measured lane was 1,021 rows/min.

`storage_events` and `attempt_events` could batch because their contracts and
native adapters already exposed `restore_batch`
(`packages/tofu-db/src/indexed_stream/migration.rs:277`,
`packages/tofu-db/src/turn/attempt_event_migration.rs:312`). The shared Python
loop batches only when the domain supplies the hook
(`tofudb_migration_import.py:5544`).

## 2. What changed

- `contracts/tofudb_ir_v1.json` now declares
  `migration.conversation.sync.event.restore_batch` in
  `conversationSyncEventOperations`.
- `sync_event_migration.rs` prepares every row (hex decode, JSON parse,
  envelope identity) before the first write, then restores the bounded run in
  one transaction with the same insert-or-match exact bytes and the same
  retention/age plus Attempt-reference indexes. A failing row aborts the whole
  batch; replay is idempotent.
- `_import_conversation_sync_events` batches 128 rows and sends the single-row
  operation for events larger than the frame-derived hex bound. Every row is
  still verified individually at domain completion and in the final source
  scan; `TOFU_MIGRATION_SKIP_ROW_VERIFY=1` only elides the redundant per-write
  re-read, exactly as documented in the cutover runbook.

## 3. Measured throughput

Fresh authority, same host, same bulk-lane environment as the baseline
(`TOFU_DB_PAYLOAD_SEGMENT_CACHE_BYTES=4294967296`,
`TOFU_DB_CHECKPOINT_MATERIALIZE_BATCH_BYTES=67108864`,
`TOFU_MIGRATION_SKIP_ROW_VERIFY=1`).

| Metric | Before | After |
|---|---:|---:|
| rows | 1,099,442 | 1,099,442 |
| restore rate | 1,021 rows/min (measured 57,552 rows) | **23,485 rows/min** |
| restore time | ~17.9 h projected | **46.8 min** |
| batch commands | none | 10,118 |
| single-row fallbacks | 57,552 + all remaining | 3,122 |
| native batch command time | n/a | 648.949 s |
| native single restore time | ~59 ms/row | 125.053 s total |
| domain completion (2,198,884 `get` + 8,590 `scan`) | not measured | 11,343.114 s |
| domain total | ~21.0 h projected | **15,025.964 s = 4:10:25** |
| overall domain rate | ~1,021 rows/min | **4,390.2 rows/min** |
| target | — | 6,783,525,484 bytes |

The restore phase alone is a 23x improvement. Domain completion is now
dominated by the pre-existing per-row verification path: exactly
2,198,884 `migration.conversation.sync.event.get` calls (two full passes over
all 1,099,442 rows) took 11,265.935 s, and 8,590 catalog pages took 77.179 s.
The checkpoint is `complete=true`, `rows=1,099,442`,
`sha256=3d4aa9ef1acf41c691371358d8e6fd45446ab3f532d2a74acde41e7fad5e5f4c`.

## 4. Correctness evidence

- `tofu-db verify` on the completed target:

  ```text
  format=tofu-db.verify.v1 verdict=ok ... payload_segments_ok=57/57
  pages_verified=571424 semantic_verified=92054
  history_blocks_verified=1014611 wal_blocks_verified=6300 missing_blocks=0
  ```

  Wall clock 25.63 s, exit 0.
- The importer's own completion pass compared every target row to the source
  document byte-for-byte (`_verify_conversation_sync_event`), then repeated
  the comparison over every source row in its final scan. The instrumented
  `get` count is exactly `2 * 1,099,442`.
- Rust: `sync_event_batch_round_trips_retention_indexes_and_replays_after_reopen`
  and `sync_event_batch_is_atomic_and_rejects_scope_conflict_and_bounds`
  cover exact bytes, retention indexes, replay after reopen, duplicate
  identity in one batch, atomic abort, owner scope and bounds.
- Python: `test_offline_child_sync_event_batch_resumes_after_verified_prefix`
  crashes after a durable checkpoint, resumes through the real native session,
  and reads back all 300 rows; `test_conversation_sync_events_use_batch_and_fall_back_for_a_large_row`
  proves the batch lane and the single-row fallback.

## 5. All-72-domain window estimate

These are projections from the measured runs; only the sync-event domain and
the 2026-11-26 domains below are directly measured.

| Component | Rows | Projected time |
|---|---:|---:|
| tenant_users/trash/conversations/attempts | 3,198 | ~5 min |
| attempt_events | 1,095,837 | 92 min (measured) |
| turns | 1,625 | ~70 min (measured window) |
| storage_events | 1,839,847 | ~184 min (114 min restore + ~70 min two-pass verify) |
| **conversation_sync_events** | **1,099,442** | **250 min (measured)** |
| remaining 64 domains (command receipts 131,678, raw archives 25,850, records 4,995, others) | ~167,000 | ~180 min |
| settle + backup + `tofu-db verify` + restart | — | ~5 min |
| **total** | **4,251,926** | **~12.9 h** |

Before the batch lane, the same table was ~29.7 h because the sync domain alone
projected to ~21 h (17.9 h restore + 3.1 h verification).

**Historical projection, not a current cutover verdict:** for that snapshot,
a clean full import was estimated at **~12.9 h**. The remaining projected
costs at the time were:

1. per-row verification: 3.13 h of `get` round trips for this domain alone.
   A batched `get`/content page would remove most of it;
2. the 131,678 single-row `command_receipts_v2` rows (~2.2 h at the measured
   single-row rate), which have no batch operation.

A sub-8-hour result after batching both lanes was only a hypothesis, not a
measured full import. The later synthetic verification-component benchmark in
`docs/STORAGE_TOFUDB.md` does not establish a current maintenance window.

## 6. Commands and artifacts

- Benchmark: `artifacts/bench.jsonl`, `artifacts/final.json`,
  `artifacts/checkpoint.json`.
- Native verify: `artifacts/verify.out`, `artifacts/verify.err`.
- The importer's completion pass itself enumerated the target through 8,590
  `scan` pages and compared every row; an additional outside scan was started
  but not completed, so it is not claimed as evidence.
- Rust remote wrapper: exits 125 with the missing Hope prerequisites
  (`docs/RUST_BUILDS.md`, "When remote builds are unavailable"); the local
  single-crate fallback ran the focused tests.

## 7. Later isolated synthetic verification-component comparison

This is a separate 2026-11-27 local scratch experiment, not another run on the
historical snapshot above and not a migration-window measurement. It used two
release binaries, disposable synthetic authorities, the same generated 2,048
rows twice, and alternated 32 logical groups of 128. The old `get` did not
check the physical document clock, so the candidate performed a stronger check.
Both arms verified exact event bytes. Fixture generation, calls and percentile
method are retained in `benchmarks/tofudb_sync_verify.py` and its meta test.
In an isolated scratch environment the benchmark invocation was
`PYTHONPATH=$PWD .venv/bin/python3 benchmarks/tofudb_sync_verify.py --before <baseline-binary> --after <candidate-binary>`;
stdout below is its complete result, including the independently calculated raw
samples in milliseconds per 128-row group. Only the synthetic fixture hash and
binary hashes are identifiers; no production content is included.

```json
{"after":{"calls":{"migration.conversation.sync.event.verify_batch":36},"p50_group_ms":10.59102,"p95_group_ms":12.500592,"rows_per_min":730864.5202095236,"samples":32,"samples_ms":[9.742865,7.630152,8.200053,8.465372,9.3786,10.530396,10.742125,12.301197,10.556856,10.526428,10.632038,10.541998,10.794583,10.858684,10.554001,10.631627,12.500592,10.37315,10.598014,10.59102,11.523754,10.948062,10.50013,12.874896,10.666412,10.61737,10.619304,10.217848,10.509107,10.708221,10.329829,10.594627]},"after_binary_sha256":"3f804863311ef748ce817aeb8d13b80b1c9339ade0de2518e1f211ce673e6efe","before":{"calls":{"migration.conversation.sync.event.get":4096},"p50_group_ms":39.082479,"p95_group_ms":44.831072,"rows_per_min":195518.2633179364,"samples":32,"samples_ms":[31.21957,33.136135,34.909931,38.810007,38.294498,39.421487,39.237761,44.831072,38.892071,38.963856,38.530842,38.804616,46.300746,39.212433,38.655556,39.038637,44.088194,39.540601,39.450381,40.400729,38.983854,39.559206,39.656169,43.968569,39.442737,39.241227,39.466,39.082479,38.98224,39.267417,38.650537,38.927417]},"before_binary_sha256":"c30db4793e9c6b511a647577d294e7c44b9c5ce53d73cae3deced61ca7a03714","fixture":{"group_rows":128,"kind":"synthetic","large_rows":[128,1024],"passes":2,"rows":2048,"sha256":"33ad778d0c6ce245be36ca33beada9a0e306ddeb55bd99516d9dbd1bc724fcc4"},"scope":"verification component only; before lacks physical-clock comparison"}
```

The 36 batch calls include split groups for the two large events. This sample
excludes source scanning, restores, both catalog walks, checkpoint and
whole-authority `tofu-db verify`. Extrapolating these component rates to the
current 1,099,442-row domain or all 72 domains would not establish elapsed
migration time; current maintenance-window eligibility remains unknown.

The same benchmark was repeated after building the final changed native source;
its stdout (exit 0) follows. This is still component-only evidence, not a
whole-import timing. The earlier run above remains visible rather than being
replaced by a favorable sample.

```json
{"after":{"calls":{"migration.conversation.sync.event.verify_batch":36},"p50_group_ms":10.94997,"p95_group_ms":12.637024,"rows_per_min":696934.2781050332,"samples":32,"samples_ms":[11.203026,8.236225,11.065207,10.820828,10.663471,11.110141,10.936475,12.637024,11.076819,9.04734,10.94997,10.675303,10.963536,10.931967,10.776033,10.789959,12.444482,10.741929,11.919674,12.471983,10.983844,11.007268,10.988673,13.042868,11.014422,10.824053,11.115612,10.69955,11.044708,10.862165,10.736669,10.84887]},"after_binary_sha256":"caef0e204451c93eb2ef341572b0fa84b5a01c0d39ad978d27aef564821773d7","before":{"calls":{"migration.conversation.sync.event.get":4096},"p50_group_ms":39.340422,"p95_group_ms":47.707963,"rows_per_min":191763.6650658198,"samples":32,"samples_ms":[31.018285,32.460979,36.363831,39.640095,38.137288,39.455779,39.135526,47.707963,45.113593,38.168798,45.729241,39.340422,46.643862,39.551178,39.38202,39.293734,50.508141,39.38732,39.712953,39.256243,38.819612,39.152638,39.436562,44.004175,39.515712,39.576536,39.04181,39.033244,39.277093,39.629285,39.099218,38.984372]},"before_binary_sha256":"c30db4793e9c6b511a647577d294e7c44b9c5ce53d73cae3deced61ca7a03714","fixture":{"group_rows":128,"kind":"synthetic","large_rows":[128,1024],"passes":2,"rows":2048,"sha256":"33ad778d0c6ce245be36ca33beada9a0e306ddeb55bd99516d9dbd1bc724fcc4"},"scope":"verification component only; before lacks physical-clock comparison"}
```
