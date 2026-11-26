# TofuDB cutover: batch conversation-sync-event restore

Status: measured 2026-11-27 on the untouched 11.76 GB production-shaped
snapshot from `docs/evidence/tofudb-cutover-measurement-20261126`.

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

**Verdict:** the sync-event restore is no longer the blocker. A clean full
import now projects to **~12.9 h**, so it can enter a single maintenance
window of **14 h or more** (for example an overnight plus early-morning
window), but it does not yet fit an 8–12 h night. The remaining gap is not
sync restore; it is:

1. per-row verification: 3.13 h of `get` round trips for this domain alone.
   A batched `get`/content page would remove most of it;
2. the 131,678 single-row `command_receipts_v2` rows (~2.2 h at the measured
   single-row rate), which have no batch operation.

With those two lanes batched, the same projection falls below 8 h without
weakening any verification.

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
